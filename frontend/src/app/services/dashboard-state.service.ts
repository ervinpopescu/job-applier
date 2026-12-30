import { Injectable, computed, inject, signal } from '@angular/core';
import { DomSanitizer, type SafeResourceUrl } from '@angular/platform-browser';
import { forkJoin, of } from 'rxjs';
import { catchError, finalize, tap } from 'rxjs/operators';
import {
  classifyHttpError,
  type AppFilterCounts,
  type ApplicationDetail,
  type ApplicationItem,
  type AuthStatusReport,
  type AutomationEvent,
  type AutomationFunnel,
  type AutomationJobStatus,
  type AutomationStatus,
  type CandidateProfile,
  type ClassifiedError,
  type MainResume,
  type PipelineStatus,
  type PublicCvPreviewResponse,
  type ResourceKey,
  type ResourceState,
  type ResourceStateStatus,
  type ScrapeRunHistoryItem,
  type ToastNotification,
  type TrackerRecord,
  type TrackerStats,
} from '../models/types';
import { ApiService, resolveFileUrl } from './api.service';
import { AuthSessionService } from './auth-session.service';
import { NotificationService } from './notification.service';
import { TakeoverVncService } from './takeover-vnc.service';

const APPS_PAGE_SIZE = 60;
const TRACKER_PAGE_SIZE = 150;
const RETRY_DELAYS_SECONDS = [5, 15, 30, 60];
const POLL_ACTIVE_MS = 2000;
const POLL_IDLE_SSE_MS = 15000;
const POLL_IDLE_FALLBACK_MS = 5000;

export type AppFilterKey =
  'all' | 'queued' | 'action_required' | 'pending' | 'applied' | 'skipped' | 'failed';

@Injectable({
  providedIn: 'root',
})
export class DashboardStateService {
  readonly api = inject(ApiService);
  readonly authSession = inject(AuthSessionService);
  readonly notifService = inject(NotificationService);
  readonly vnc = inject(TakeoverVncService);
  private sanitizer = inject(DomSanitizer);

  // Core data signals
  stats = signal<TrackerStats | null>(null);
  automationFunnel = signal<AutomationFunnel | null>(null);
  isFunnelLoading = signal(false);
  funnelError = signal<string | null>(null);

  applications = signal<ApplicationItem[]>([]);
  applicationsTotal = signal(0);
  applicationsVersion = signal<string | null>(null);
  appCounts = signal<AppFilterCounts>({
    all: 0,
    queued: 0,
    action_required: 0,
    pending: 0,
    applied: 0,
    skipped: 0,
    failed: 0,
  });
  appFilter = signal<AppFilterKey>('all');
  searchQuery = signal('');
  isLoadingApps = signal(false);
  isLoadingMoreApps = signal(false);
  selectedAppIds = signal<Set<string>>(new Set());

  trackerRecords = signal<TrackerRecord[]>([]);
  trackerTotal = signal(0);
  trackerUnfilteredTotal = signal<number | null>(null);
  trackerVersion = signal<string | null>(null);
  trackerFilter = signal('');
  trackerLoadedFilter = signal('');
  trackerSortCol = signal<
    'timestamp' | 'company' | 'title' | 'platform' | 'status' | 'submission_type'
  >('timestamp');
  trackerSortAsc = signal(false);
  isLoadingTracker = signal(false);
  isLoadingMoreTracker = signal(false);
  selectedTrackerKeys = signal<Set<string>>(new Set());

  pipelineStatus = signal<PipelineStatus | null>(null);
  automationStatus = signal<AutomationStatus | null>(null);
  scrapeHistory = signal<ScrapeRunHistoryItem[]>([]);

  profile = signal<CandidateProfile | null>(null);
  profileBaseline = signal<string>('');
  private profileLoaded = false;
  isSavingProfile = signal(false);
  profileLastSavedAt = signal<string | null>(null);

  appAutomationJobs = signal<AutomationJobStatus[]>([]);
  appAutomationEvents = signal<AutomationEvent[]>([]);
  isLoadingAppHistory = signal(false);

  isPruningInactive = signal(false);
  isPruningRegion = signal(false);

  publicCvPreview = signal<PublicCvPreviewResponse | null>(null);
  isLoadingPublicCv = signal(false);

  authStatus = signal<AuthStatusReport | null>(null);
  isSyncingAuth = signal(false);
  loggingOutPlatform = signal<string | null>(null);
  launchingPlatform = signal<string | null>(null);
  authActionNotice = signal<{
    type: 'info' | 'warning' | 'error' | 'success';
    message: string;
  } | null>(null);

  // Loading & action flags
  isLoading = signal(true);
  isRefreshing = signal(false);
  isImporting = signal(false);
  isResumingAutomation = signal(false);
  isStoppingAutomation = signal(false);
  isClearingAutomation = signal(false);
  isRegeneratingCv = signal<Record<string, boolean>>({});
  verificationCodeInput = signal('');

  // Shared overlays / modals
  selectedApp = signal<ApplicationDetail | null>(null);
  coverLetterDraft = signal('');
  isSavingCoverLetter = signal(false);
  notesDraft = signal('');
  isSavingNotes = signal(false);

  cancelJobModalId = signal<string | null>(null);
  isCancellingJob = signal(false);

  diagModalOpen = signal(false);
  diagData = signal<Record<string, unknown> | null>(null);

  resolveModalOpen = signal(false);
  resolveTargetJobId = signal('');
  resolveAnswerText = signal('');
  resolveQuestionKey = signal('');
  resolveScope = signal<'global' | 'employer' | 'job'>('global');
  isResolvingJob = signal(false);

  resumeModalOpen = signal(false);
  mainResume = signal<MainResume | null>(null);
  resumeViewStatus = signal<'idle' | 'loading' | 'ready' | 'error'>('idle');
  resumeViewerMode = signal<'structured' | 'preview'>('structured');
  resumeViewError = signal<string | null>(null);

  notificationsDrawerOpen = signal(false);

  // Toast
  toast = signal<ToastNotification>({ visible: false, message: '', type: 'info' });
  private toastTimerId: ReturnType<typeof setTimeout> | null = null;

  // Resource health & backoff
  resourceStates = signal<Record<ResourceKey, ResourceState>>({
    stats: { status: 'idle', error: null, lastSuccess: null },
    applications: { status: 'idle', error: null, lastSuccess: null },
    tracker: { status: 'idle', error: null, lastSuccess: null },
    profile: { status: 'idle', error: null, lastSuccess: null },
    auth: { status: 'idle', error: null, lastSuccess: null },
    pipeline: { status: 'idle', error: null, lastSuccess: null },
    automation: { status: 'idle', error: null, lastSuccess: null },
  });
  retryAttempt = signal(1);
  retryCountdown = signal(0);
  isRetrying = signal(false);

  private pollTimerId: ReturnType<typeof setTimeout> | null = null;
  private retryTimerId: ReturnType<typeof setInterval> | null = null;
  private visibilityListener: (() => void) | null = null;
  private appsRequestSeq = 0;
  private trackerRequestSeq = 0;
  private trackerUnfilteredSeq = 0;
  private reviewModalSeq = 0;
  private coverLetterSaveSeq = 0;
  private coverLetterSavedSeq = 0;
  private cvRegenDetailSeq = 0;
  private trackerStatusEpoch = 0;
  private trackerStatusSeq = new Map<string, number>();
  private trackerConfirmedStatus = new Map<string, string>();
  private trackerStatusInFlight = new Map<string, string>();
  private trackerStatusPending = new Map<
    string,
    { status: string; seq: number; onError?: (restoredStatus?: string) => void }
  >();
  private pendingUnfilteredTracker = false;
  private importEpoch = 0;
  private initialized = false;
  private unsubSessionBlocked: (() => void) | null = null;
  private unsubSessionRestored: (() => void) | null = null;
  private safeUrlCache = new Map<string, SafeResourceUrl>();

  // Derived signals
  hasMoreApplications = computed(() => this.applications().length < this.applicationsTotal());
  canLoadMoreApplications = computed(
    () => this.hasMoreApplications() && !this.isLoadingApps() && !this.isLoadingMoreApps(),
  );
  hasMoreTracker = computed(() => this.trackerRecords().length < this.trackerTotal());
  isTrackerFilterTransitioning = computed(
    () => this.trackerFilter() !== this.trackerLoadedFilter() || this.isLoadingTracker(),
  );
  canLoadMoreTracker = computed(
    () =>
      this.hasMoreTracker() &&
      !this.isLoadingTracker() &&
      !this.isLoadingMoreTracker() &&
      !this.isTrackerFilterTransitioning(),
  );
  selectedAppCount = computed(() => this.selectedAppIds().size);

  degradedResourceNames = computed(() => {
    const labels: Record<ResourceKey, string> = {
      stats: 'Stats',
      applications: 'Applications',
      tracker: 'Tracker',
      profile: 'Profile',
      auth: 'Auth Status',
      pipeline: 'Pipeline',
      automation: 'Automation',
    };
    const states = this.resourceStates();
    return (Object.keys(states) as ResourceKey[])
      .filter((k) => states[k].status === 'error')
      .map((k) => labels[k]);
  });

  hasDegradedResources = computed(
    () => !this.authSession.isSessionBlocked() && this.degradedResourceNames().length > 0,
  );

  isAutomationBannerVisible = computed(
    () =>
      !this.authSession.isSessionBlocked() &&
      Boolean(
        this.notifService.isPaused() ||
        this.notifService.isStopped() ||
        this.automationStatus()?.is_waiting_for_code,
      ),
  );

  primaryDegradedMessage = computed(() => {
    const states = this.resourceStates();
    for (const key of Object.keys(states) as ResourceKey[]) {
      if (states[key].error) {
        return states[key].error!.message;
      }
    }
    return 'Some dashboard data could not be refreshed.';
  });

  isProfileDirty = computed(() => {
    const current = this.profile();
    const base = this.profileBaseline();
    if (!current || !base) return false;
    return JSON.stringify(current) !== base;
  });

  connectedPlatformCount = computed(() => {
    const platforms = this.authStatus()?.platforms;
    if (!platforms) return 0;
    return Object.values(platforms).filter((p) => p.status === 'logged_in').length;
  });

  totalPlatformCount = computed(() => {
    const platforms = this.authStatus()?.platforms;
    return platforms ? Object.keys(platforms).length : 4;
  });

  systemHealthStatus = computed<
    'healthy' | 'running' | 'paused' | 'stopped' | 'degraded' | 'auth_blocked'
  >(() => {
    if (this.authSession.isSessionBlocked()) return 'auth_blocked';
    if (this.notifService.isStopped() || this.automationStatus()?.is_stopped) return 'stopped';
    if (
      this.notifService.isPaused() ||
      this.automationStatus()?.is_paused ||
      this.automationStatus()?.is_waiting_for_code
    ) {
      return 'paused';
    }
    if (this.hasDegradedResources()) return 'degraded';
    if (this.pipelineStatus()?.is_running || this.automationStatus()?.is_active) return 'running';
    return 'healthy';
  });

  systemHealthLabel = computed(() => {
    switch (this.systemHealthStatus()) {
      case 'auth_blocked':
        return 'Session Expired';
      case 'stopped':
        return 'Emergency Stop';
      case 'paused':
        return 'Action Required';
      case 'degraded':
        return 'Degraded';
      case 'running':
        return 'Worker Active';
      default:
        return 'System Ready';
    }
  });

  filteredTrackerRecords = computed(() => {
    const records = [...this.trackerRecords()];
    const col = this.trackerSortCol();
    const asc = this.trackerSortAsc();
    records.sort((a, b) => {
      const av = String(a[col] ?? '').toLowerCase();
      const bv = String(b[col] ?? '').toLowerCase();
      const cmp = av.localeCompare(bv);
      return asc ? cmp : -cmp;
    });
    return records;
  });

  trackerSummary = computed(() => {
    const tr = this.stats()?.tracker;
    const platforms: Record<string, number> = {};
    if (tr?.platforms) {
      for (const [name, count] of Object.entries(tr.platforms)) {
        const key = (name || 'generic').toLowerCase();
        platforms[key] = (platforms[key] || 0) + count;
      }
    }
    if (tr) {
      // /api/stats.tracker already merges deduplicated folder-only records; never fabricate
      // synthetic Generic applied rows from a stale cached trackerUnfilteredTotal.
      return {
        total: tr.total_records,
        applied: tr.applied,
        failed: tr.failed,
        platforms,
      };
    }
    const unfilteredTotal = this.trackerUnfilteredTotal();
    const total =
      unfilteredTotal !== null ? unfilteredTotal : this.trackerFilter() ? 0 : this.trackerTotal();
    return { total, applied: 0, failed: 0, platforms };
  });

  overviewAppliedCount = computed(() =>
    this.stats()?.tracker ? this.trackerSummary().applied : this.appCounts().applied,
  );

  init(): void {
    if (this.initialized) return;
    this.initialized = true;

    this.vnc.configureCallbacks(
      (msg, type) => this.showToast(msg, type),
      () => {
        this.refreshAutomationStatus();
        this.loadApplications();
      },
    );

    this.unsubSessionBlocked = this.authSession.onSessionBlocked(() => {
      this.stopPolling();
      this.stopRetryBackoff();
      this.notifService.disconnectEventStream();
      this.vnc.deactivate();
      this.clearPrivateState();
    });

    this.unsubSessionRestored = this.authSession.onSessionRestored(() => {
      this.notifService.sessionExpired.set(false);
      this.notifService.connectEventStream((msg, type) => this.showToast(msg, type));
      this.loadInitialData();
      this.startPolling();
    });

    if (typeof document !== 'undefined') {
      this.visibilityListener = () => {
        if (document.visibilityState === 'visible') {
          if (!this.authSession.isSessionBlocked()) {
            this.refreshPoll();
            this.scheduleNextPoll();
          }
        } else {
          this.stopPolling();
        }
      };
      document.addEventListener('visibilitychange', this.visibilityListener);
    }

    if (this.authSession.hasPendingLocalSignOut()) {
      this.authSession.refreshSession(false);
      return;
    }
    if (this.authSession.isSessionBlocked()) {
      return;
    }
    this.authSession.refreshSession(false);
    this.notifService.connectEventStream((msg, type) => {
      if (this.notifService.sessionExpired()) {
        this.authSession.markSessionExpired('Event stream reported session expiry.');
        return;
      }
      this.showToast(msg, type);
    });
    this.loadInitialData();
    this.startPolling();
  }

  destroy(): void {
    this.stopPolling();
    this.stopRetryBackoff();
    if (this.toastTimerId) clearTimeout(this.toastTimerId);
    if (this.visibilityListener && typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', this.visibilityListener);
      this.visibilityListener = null;
    }
    this.notifService.disconnectEventStream();
    this.vnc.deactivate();
    this.unsubSessionBlocked?.();
    this.unsubSessionRestored?.();
    this.initialized = false;
  }

  private clearPrivateState(): void {
    this.stats.set(null);
    this.automationFunnel.set(null);
    this.applications.set([]);
    this.applicationsTotal.set(0);
    this.applicationsVersion.set(null);
    this.selectedAppIds.set(new Set());
    this.trackerRequestSeq += 1;
    this.trackerUnfilteredSeq += 1;
    this.reviewModalSeq += 1;
    this.coverLetterSaveSeq += 1;
    this.coverLetterSavedSeq += 1;
    this.cvRegenDetailSeq += 1;
    this.trackerStatusEpoch += 1;
    this.trackerStatusSeq.clear();
    this.trackerConfirmedStatus.clear();
    this.trackerStatusInFlight.clear();
    this.trackerStatusPending.clear();
    this.pendingUnfilteredTracker = false;
    this.trackerRecords.set([]);
    this.trackerTotal.set(0);
    this.trackerUnfilteredTotal.set(null);
    this.trackerVersion.set(null);
    this.trackerLoadedFilter.set(this.trackerFilter());
    this.isLoadingTracker.set(false);
    this.selectedTrackerKeys.set(new Set());
    this.pipelineStatus.set(null);
    this.automationStatus.set(null);
    this.profile.set(null);
    this.profileBaseline.set('');
    this.profileLoaded = false;
    this.publicCvPreview.set(null);
    this.authStatus.set(null);
    this.authActionNotice.set(null);
    this.selectedApp.set(null);
    this.coverLetterDraft.set('');
    this.notesDraft.set('');
    this.cancelJobModalId.set(null);
    this.diagData.set(null);
    this.diagModalOpen.set(false);
    this.resolveModalOpen.set(false);
    this.resolveTargetJobId.set('');
    this.resolveAnswerText.set('');
    this.resolveQuestionKey.set('');
    this.resumeModalOpen.set(false);
    this.mainResume.set(null);
    this.notificationsDrawerOpen.set(false);
    this.appAutomationJobs.set([]);
    this.appAutomationEvents.set([]);
    this.notifService.notifications.set([]);
    this.notifService.unreadCount.set(0);
  }

  otherOperatorHasControl = computed(() => {
    const t = this.vnc.takeoverStatus();
    return Boolean(t?.is_takeover_active && !t.is_current_owner);
  });

  setResourceStatus(
    key: ResourceKey,
    status: ResourceStateStatus,
    error: ClassifiedError | null = null,
  ): void {
    this.resourceStates.update((prev) => ({
      ...prev,
      [key]: {
        status,
        error: status === 'loading' ? prev[key].error : error,
        lastSuccess: status === 'ready' ? new Date() : prev[key].lastSuccess,
      },
    }));
    if (status === 'error' && !this.isRetrying() && !this.authSession.isSessionBlocked()) {
      this.ensureRetryBackoff();
    } else if (status === 'ready') {
      const hasAnyError = Object.values(this.resourceStates()).some((s) => s.error !== null);
      if (!hasAnyError) {
        this.stopRetryBackoff();
        this.retryAttempt.set(1);
      }
    }
  }

  private ensureRetryBackoff(): void {
    if (this.retryTimerId || this.authSession.isSessionBlocked()) return;
    const stepIndex = Math.min(
      Math.max(0, this.retryAttempt() - 1),
      RETRY_DELAYS_SECONDS.length - 1,
    );
    const delay = RETRY_DELAYS_SECONDS[stepIndex];
    this.retryCountdown.set(delay);
    this.retryTimerId = setInterval(() => {
      if (this.authSession.isSessionBlocked()) {
        this.stopRetryBackoff();
        return;
      }
      const next = this.retryCountdown() - 1;
      if (next <= 0) {
        this.stopRetryBackoff();
        this.retryFailedResources();
      } else {
        this.retryCountdown.set(next);
      }
    }, 1000);
  }

  private stopRetryBackoff(): void {
    if (this.retryTimerId) {
      clearInterval(this.retryTimerId);
      this.retryTimerId = null;
    }
  }

  pollIntervalMs(): number {
    const active =
      Boolean(this.automationStatus()?.is_active) ||
      Boolean(this.pipelineStatus()?.is_running) ||
      this.vnc.active();
    if (active) return POLL_ACTIVE_MS;
    return this.notifService.streamConnected() ? POLL_IDLE_SSE_MS : POLL_IDLE_FALLBACK_MS;
  }

  startPolling(): void {
    this.scheduleNextPoll();
  }

  private scheduleNextPoll(): void {
    this.stopPolling();
    if (this.authSession.isSessionBlocked()) return;
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
    this.pollTimerId = setTimeout(() => {
      this.pollTimerId = null;
      if (this.authSession.isSessionBlocked()) return;
      if (this.notifService.sessionExpired()) {
        this.authSession.markSessionExpired();
        return;
      }
      if (typeof document === 'undefined' || document.visibilityState !== 'hidden') {
        this.refreshPoll();
      }
      this.scheduleNextPoll();
    }, this.pollIntervalMs());
  }

  stopPolling(): void {
    if (this.pollTimerId) {
      clearTimeout(this.pollTimerId);
      this.pollTimerId = null;
    }
  }

  refreshPoll(): void {
    const states = this.resourceStates();
    if (!states.automation.error) this.fetchAutomationStatus().subscribe();
    if (!states.pipeline.error) this.fetchPipelineStatus().subscribe();
    if (
      !states.stats.error &&
      (this.pipelineStatus()?.is_running || this.automationStatus()?.is_active)
    ) {
      this.fetchStats().subscribe();
    }
  }

  loadInitialData(): void {
    if (this.authSession.isSessionBlocked()) return;
    this.isLoading.set(true);
    forkJoin([
      this.fetchStats(),
      this.fetchApplications(false),
      this.fetchPipelineStatus(),
      this.fetchAutomationStatus(),
      this.fetchAutomationFunnel(),
      this.fetchAuthStatus(),
    ])
      .pipe(finalize(() => this.isLoading.set(false)))
      .subscribe();
  }

  refreshAll(): void {
    if (this.authSession.isSessionBlocked()) return;
    this.isRefreshing.set(true);
    if (this.trackerFilter()) {
      this.fetchTrackerUnfilteredTotal();
    }
    forkJoin([
      this.fetchStats(),
      this.fetchApplications(false),
      this.fetchTracker(false),
      this.fetchPipelineStatus(),
      this.fetchAutomationStatus(),
      this.fetchAutomationFunnel(),
      this.fetchAuthStatus(),
    ])
      .pipe(finalize(() => this.isRefreshing.set(false)))
      .subscribe();
  }

  retryFailedResources(): void {
    if (this.authSession.isSessionBlocked() || this.isRetrying()) return;
    const states = this.resourceStates();
    const tasks = [];
    if (states.stats.error) tasks.push(this.fetchStats());
    if (states.applications.error) tasks.push(this.fetchApplications(false));
    if (states.tracker.error) tasks.push(this.fetchTracker(false));
    if (states.profile.error) tasks.push(this.fetchProfile());
    if (states.auth.error) tasks.push(this.fetchAuthStatus());
    if (states.pipeline.error) tasks.push(this.fetchPipelineStatus());
    if (states.automation.error) tasks.push(this.fetchAutomationStatus());
    if (this.funnelError()) tasks.push(this.fetchAutomationFunnel());
    if (tasks.length === 0) return;

    this.stopRetryBackoff();
    this.isRetrying.set(true);
    forkJoin(tasks)
      .pipe(
        finalize(() => {
          this.isRetrying.set(false);
          const stillDegraded = Object.values(this.resourceStates()).some((s) => s.error !== null);
          if (stillDegraded) {
            this.retryAttempt.update((a) => a + 1);
            this.ensureRetryBackoff();
          } else {
            this.retryAttempt.set(1);
            this.retryCountdown.set(0);
          }
        }),
      )
      .subscribe();
  }

  // --- Fetchers ---

  fetchStats() {
    this.setResourceStatus('stats', 'loading');
    return this.api.getStats().pipe(
      tap((data) => {
        this.stats.set(data);
        this.setResourceStatus('stats', 'ready');
      }),
      catchError((err) => {
        this.setResourceStatus('stats', 'error', classifyHttpError(err, '/api/stats'));
        return of(null);
      }),
    );
  }

  fetchAutomationFunnel() {
    this.isFunnelLoading.set(true);
    return this.api.getAutomationFunnel().pipe(
      tap((data) => {
        this.automationFunnel.set(data);
        this.funnelError.set(null);
        this.isFunnelLoading.set(false);
      }),
      catchError(() => {
        this.funnelError.set('Automation metrics are temporarily unavailable.');
        this.isFunnelLoading.set(false);
        return of(null);
      }),
    );
  }

  fetchApplications(append = false) {
    const seq = ++this.appsRequestSeq;
    const epoch = this.importEpoch;
    const filter = this.appFilter();
    const search = this.searchQuery();
    const offset = append ? this.applications().length : 0;

    if (append) {
      this.isLoadingMoreApps.set(true);
    } else {
      this.isLoadingApps.set(true);
      this.setResourceStatus('applications', 'loading');
    }

    return this.api.getApplications(search, APPS_PAGE_SIZE, offset, undefined, filter).pipe(
      tap((res) => {
        if (seq !== this.appsRequestSeq || epoch !== this.importEpoch) return;
        const prevVersion = this.applicationsVersion();
        if (append && prevVersion && res.version && res.version !== prevVersion) {
          this.applicationsVersion.set(res.version);
          this.fetchApplications(false).subscribe();
          return;
        }
        if (res.version) this.applicationsVersion.set(res.version);
        if (res.counts) this.appCounts.set(res.counts);
        this.applicationsTotal.set(res.total);
        if (append) {
          const existingIds = new Set(this.applications().map((a) => a.id));
          const merged = [
            ...this.applications(),
            ...res.items.filter((i) => !existingIds.has(i.id)),
          ];
          this.applications.set(merged);
        } else {
          this.applications.set(res.items);
        }
        this.setResourceStatus('applications', 'ready');
      }),
      catchError((err) => {
        if (seq === this.appsRequestSeq) {
          this.setResourceStatus(
            'applications',
            'error',
            classifyHttpError(err, '/api/applications'),
          );
        }
        return of(null);
      }),
      finalize(() => {
        if (seq === this.appsRequestSeq) {
          this.isLoadingApps.set(false);
          this.isLoadingMoreApps.set(false);
        }
      }),
    );
  }

  loadApplications(): void {
    this.fetchApplications(false).subscribe();
  }

  loadMoreApplications(): void {
    if (!this.canLoadMoreApplications()) return;
    this.fetchApplications(true).subscribe();
  }

  setAppFilter(filter: AppFilterKey): void {
    if (this.appFilter() === filter) return;
    this.appFilter.set(filter);
    this.selectedAppIds.set(new Set());
    this.loadApplications();
  }

  private fetchTrackerUnfilteredTotal(): void {
    const unfilteredSeq = ++this.trackerUnfilteredSeq;
    const epoch = this.importEpoch;
    this.pendingUnfilteredTracker = true;
    this.api
      .getTracker('', 1, 0)
      .pipe(
        tap((res) => {
          if (epoch !== this.importEpoch || unfilteredSeq !== this.trackerUnfilteredSeq) return;
          this.trackerUnfilteredTotal.set(res.total);
        }),
        catchError(() => of(null)),
        finalize(() => {
          if (unfilteredSeq === this.trackerUnfilteredSeq) {
            this.pendingUnfilteredTracker = false;
          }
        }),
      )
      .subscribe();
  }

  fetchTracker(append = false) {
    const seq = ++this.trackerRequestSeq;
    const epoch = this.importEpoch;
    const status = this.trackerFilter();
    const offset = append ? this.trackerRecords().length : 0;
    const unfilteredSeq = !status ? ++this.trackerUnfilteredSeq : 0;
    if (!status) {
      this.pendingUnfilteredTracker = true;
    } else if (
      !append &&
      this.trackerUnfilteredTotal() === null &&
      !this.pendingUnfilteredTracker
    ) {
      this.fetchTrackerUnfilteredTotal();
    }

    if (append) {
      this.isLoadingMoreTracker.set(true);
    } else {
      this.isLoadingTracker.set(true);
      this.isLoadingMoreTracker.set(false);
      this.setResourceStatus('tracker', 'loading');
    }

    return this.api.getTracker(status, TRACKER_PAGE_SIZE, offset).pipe(
      tap((res) => {
        if (epoch !== this.importEpoch) return;
        if (!status && unfilteredSeq === this.trackerUnfilteredSeq) {
          this.trackerUnfilteredTotal.set(res.total);
        }
        if (seq !== this.trackerRequestSeq) return;
        const prevVersion = this.trackerVersion();
        if (append && prevVersion && res.version && res.version !== prevVersion) {
          this.trackerVersion.set(res.version);
          this.fetchTracker(false).subscribe();
          return;
        }
        if (res.version) this.trackerVersion.set(res.version);
        this.trackerTotal.set(res.total);
        const records = this.applyInFlightTrackerStatuses(res.records);
        if (append) {
          this.trackerRecords.set([...this.trackerRecords(), ...records]);
        } else {
          this.trackerRecords.set(records);
          this.trackerLoadedFilter.set(status);
          const loadedKeys = new Set(records.map((row) => this.trackerRowKey(row)));
          this.selectedTrackerKeys.update((prev) => {
            const next = new Set<string>();
            for (const key of prev) {
              if (loadedKeys.has(key)) next.add(key);
            }
            return next;
          });
        }
        this.setResourceStatus('tracker', 'ready');
      }),
      catchError((err) => {
        if (seq === this.trackerRequestSeq) {
          this.setResourceStatus('tracker', 'error', classifyHttpError(err, '/api/tracker'));
        }
        return of(null);
      }),
      finalize(() => {
        if (!status && unfilteredSeq === this.trackerUnfilteredSeq) {
          this.pendingUnfilteredTracker = false;
        }
        if (seq === this.trackerRequestSeq) {
          this.isLoadingTracker.set(false);
          this.isLoadingMoreTracker.set(false);
        }
      }),
    );
  }

  loadTracker(): void {
    this.fetchTracker(false).subscribe();
  }

  setTrackerFilter(status: string): void {
    if (this.trackerFilter() === status) return;
    this.trackerFilter.set(status);
    this.selectedTrackerKeys.set(new Set());
    this.loadTracker();
  }

  loadMoreTracker(): void {
    if (!this.canLoadMoreTracker()) return;
    this.fetchTracker(true).subscribe();
  }

  fetchPipelineStatus() {
    return this.api.getPipelineStatus().pipe(
      tap((data) => {
        const wasRunning = this.pipelineStatus()?.is_running;
        this.pipelineStatus.set(data);
        this.setResourceStatus('pipeline', 'ready');
        if (wasRunning && !data.is_running) {
          this.updateLatestScrapeRun(
            data.status === 'failed' ? 'failed' : 'completed',
            data.error || 'Run finished.',
          );
          this.loadApplications();
          this.fetchStats().subscribe();
        }
      }),
      catchError((err) => {
        this.setResourceStatus('pipeline', 'error', classifyHttpError(err, '/api/pipeline/status'));
        return of(null);
      }),
    );
  }

  fetchAutomationStatus() {
    return this.api.getAutomationStatus().pipe(
      tap((data) => {
        this.automationStatus.set(data);
        this.notifService.isPaused.set(Boolean(data.is_paused));
        this.notifService.isStopped.set(Boolean(data.is_stopped));
        this.notifService.activeJob.set(data.active_job ?? null);
        this.setResourceStatus('automation', 'ready');
      }),
      catchError((err) => {
        this.setResourceStatus(
          'automation',
          'error',
          classifyHttpError(err, '/api/automation/status'),
        );
        return of(null);
      }),
    );
  }

  refreshAutomationStatus(): void {
    this.fetchAutomationStatus().subscribe();
  }

  fetchProfile() {
    this.setResourceStatus('profile', 'loading');
    return this.api.getProfile().pipe(
      tap((data) => {
        this.profile.set(data);
        this.profileBaseline.set(JSON.stringify(data));
        this.profileLoaded = true;
        this.setResourceStatus('profile', 'ready');
      }),
      catchError((err) => {
        this.setResourceStatus('profile', 'error', classifyHttpError(err, '/api/profile'));
        return of(null);
      }),
    );
  }

  loadProfile(force = false): void {
    if (force || !this.profileLoaded) {
      this.fetchProfile().subscribe();
    }
    if (force || !this.publicCvPreview()) {
      this.loadPublicCvPreview();
    }
  }

  loadPublicCvPreview(): void {
    this.isLoadingPublicCv.set(true);
    this.api
      .getPublicCvPreview()
      .pipe(finalize(() => this.isLoadingPublicCv.set(false)))
      .subscribe({
        next: (res) => this.publicCvPreview.set(res),
        error: () =>
          this.publicCvPreview.set({
            status: 'unavailable',
            preview: null,
            error: 'Unable to load public CV preview.',
          }),
      });
  }

  saveProfile(updated: CandidateProfile): void {
    const submitted = { ...updated };
    const submittedJson = JSON.stringify(submitted);
    this.isSavingProfile.set(true);
    this.api
      .updateProfile(submitted)
      .pipe(finalize(() => this.isSavingProfile.set(false)))
      .subscribe({
        next: () => {
          this.profileBaseline.set(submittedJson);
          // Preserve edits typed while the save request was in flight.
          if (JSON.stringify(this.profile()) === submittedJson) {
            this.profile.set(submitted);
          }
          this.profileLastSavedAt.set(new Date().toLocaleTimeString());
          this.showToast('Candidate profile saved.', 'success');
        },
        error: (err) => {
          this.showToast(classifyHttpError(err).message || 'Failed to save profile.', 'error');
        },
      });
  }

  discardProfileChanges(): void {
    const base = this.profileBaseline();
    if (!base) return;
    try {
      this.profile.set(JSON.parse(base) as CandidateProfile);
      this.showToast('Reverted unsaved profile changes.', 'info');
    } catch {
      this.loadProfile(true);
    }
  }

  // --- Auth (Site / Job-Board Sessions) ---

  fetchAuthStatus() {
    this.setResourceStatus('auth', 'loading');
    return this.api.getAuthStatus().pipe(
      tap((data) => {
        this.authStatus.set(data);
        this.setResourceStatus('auth', 'ready');
      }),
      catchError((err) => {
        this.setResourceStatus('auth', 'error', classifyHttpError(err, '/api/auth/status'));
        return of(null);
      }),
    );
  }

  syncDesktopChrome(): void {
    if (this.isSyncingAuth()) return;
    this.isSyncingAuth.set(true);
    this.authActionNotice.set(null);
    this.api
      .syncDesktopChrome()
      .pipe(finalize(() => this.isSyncingAuth.set(false)))
      .subscribe({
        next: (res) => {
          const msg = res.message || 'Synced browser cookies from desktop Chrome.';
          this.authActionNotice.set({ type: 'success', message: msg });
          this.showToast(msg, 'success');
          this.fetchAuthStatus().subscribe();
        },
        error: (err) => {
          const msg = classifyHttpError(err).message || 'Could not sync desktop Chrome cookies.';
          this.authActionNotice.set({ type: 'warning', message: msg });
          this.showToast(msg, 'warning');
        },
      });
  }

  launchPlatformLogin(platform: string): void {
    if (this.launchingPlatform()) return;
    this.launchingPlatform.set(platform);
    this.authActionNotice.set(null);
    this.api
      .launchAuthLogin(platform)
      .pipe(finalize(() => this.launchingPlatform.set(null)))
      .subscribe({
        next: (res) => {
          const msg = String(res['message'] || `Login window started for ${platform}.`);
          this.authActionNotice.set({ type: 'info', message: msg });
          this.showToast(msg, 'info');
          this.fetchAuthStatus().subscribe();
        },
        error: (err) => {
          const status = (err as { status?: number })?.status;
          if (status === 503) {
            const msg = `Direct Chromium launch from the web container is disabled for security. Run "job-applier auth login ${platform}" on your host, use 1-Click Chrome Sync above, or sign in through Live View.`;
            this.authActionNotice.set({ type: 'warning', message: msg });
            this.showToast(msg, 'warning');
            return;
          }
          const msg = classifyHttpError(err).message || `Unable to start login for ${platform}.`;
          this.authActionNotice.set({ type: 'error', message: msg });
          this.showToast(msg, 'error');
        },
      });
  }

  logoutPlatform(platform = 'all'): void {
    if (this.loggingOutPlatform()) return;
    this.loggingOutPlatform.set(platform);
    this.authActionNotice.set(null);
    this.api
      .logoutPlatform(platform)
      .pipe(finalize(() => this.loggingOutPlatform.set(null)))
      .subscribe({
        next: (res) => {
          this.authStatus.set({
            profile_dir: res.profile_dir,
            platforms: res.platforms,
          });
          this.authActionNotice.set({ type: 'success', message: res.message });
          this.showToast(res.message, 'success');
        },
        error: (err) => {
          const status = (err as { status?: number })?.status;
          const retryable = Boolean((err as { error?: { retryable?: boolean } })?.error?.retryable);
          const msg = classifyHttpError(err).message || `Unable to clear session for ${platform}.`;
          const noticeType = status === 503 ? 'warning' : 'error';
          const displayMsg =
            status === 503 && retryable ? `${msg} Please try again in a moment.` : msg;
          this.authActionNotice.set({ type: noticeType, message: displayMsg });
          this.showToast(displayMsg, noticeType);
        },
      });
  }

  // --- Scraping / Pipeline ---

  startScrapePipeline(
    payload: {
      terms: string[];
      locations: string[];
      limit: number;
      sites: string[];
      is_remote: boolean;
      region: string;
      countries: string[];
      auto_apply: boolean;
    },
    onStarted?: () => void,
  ): void {
    const startedAt = new Date().toLocaleTimeString();
    this.api.runPipeline(payload).subscribe({
      next: (res) => {
        const msg = String(res['message'] || 'Scraping pipeline started.');
        const unused = Array.isArray(res['unused_settings'])
          ? (res['unused_settings'] as string[])
          : [];
        this.scrapeHistory.update((h) => [
          {
            startedAt,
            terms: payload.terms,
            sites: payload.sites,
            region: payload.region,
            status: 'running',
            message: msg,
          },
          ...h.slice(0, 19),
        ]);
        if (unused.length > 0) {
          this.showToast(`${msg} Ignored unsupported settings: ${unused.join(', ')}.`, 'warning');
        } else {
          this.showToast(msg, 'success');
        }
        this.fetchPipelineStatus().subscribe();
        onStarted?.();
      },
      error: (err) => {
        const msg = classifyHttpError(err).message || 'Failed to start scraping pipeline.';
        this.scrapeHistory.update((h) => [
          {
            startedAt,
            finishedAt: new Date().toLocaleTimeString(),
            terms: payload.terms,
            sites: payload.sites,
            region: payload.region,
            status: 'failed',
            message: msg,
          },
          ...h.slice(0, 19),
        ]);
        this.showToast(msg, 'error');
      },
    });
  }

  private updateLatestScrapeRun(status: 'completed' | 'failed', message: string): void {
    this.scrapeHistory.update((list) => {
      if (list.length === 0 || list[0].status !== 'running') return list;
      const [first, ...rest] = list;
      return [{ ...first, status, message, finishedAt: new Date().toLocaleTimeString() }, ...rest];
    });
  }

  clearConsoleLogs(): void {
    this.api.clearLogs().subscribe({
      next: () => {
        this.pipelineStatus.update((p) => (p ? { ...p, logs: [] } : p));
        this.showToast('Console logs cleared.', 'info');
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Unable to clear logs.', 'error'),
    });
  }

  // --- Applications & Automation Actions ---

  private static readonly RESOLVABLE_JOB_STATES = new Set([
    'auth_required',
    'mfa_required',
    'captcha_required',
    'unknown_question',
    'site_changed',
    'ambiguous_submission',
  ]);
  private static readonly TAKEOVER_JOB_STATES = new Set([
    ...DashboardStateService.RESOLVABLE_JOB_STATES,
    'manual',
    'manual_takeover',
    'action_required',
    'claimed',
    'navigating',
    'filling',
    'validating',
  ]);
  private static readonly SKIPPABLE_JOB_STATES = new Set([
    ...DashboardStateService.TAKEOVER_JOB_STATES,
    'ready',
    'retry_wait',
  ]);

  bannerJobTarget = computed<{ id: string; state: string } | null>(() => {
    const active = this.automationStatus()?.active_job;
    if (!active || typeof active !== 'object') return null;
    const id = typeof active['id'] === 'string' ? active['id'].trim() : '';
    const jobState = typeof active['state'] === 'string' ? active['state'].trim() : '';
    if (!id || !jobState || active['is_cancelled']) return null;
    return { id, state: jobState };
  });

  canResolveJob(jobId?: string | null, state?: string | null): boolean {
    return !!jobId && DashboardStateService.RESOLVABLE_JOB_STATES.has((state || '').toLowerCase());
  }

  canTakeoverJob(jobId?: string | null, state?: string | null): boolean {
    return !!jobId && DashboardStateService.TAKEOVER_JOB_STATES.has((state || '').toLowerCase());
  }

  canSkipJob(jobId?: string | null, state?: string | null): boolean {
    return !!jobId && DashboardStateService.SKIPPABLE_JOB_STATES.has((state || '').toLowerCase());
  }

  isFolderOnlyId(id: string): boolean {
    return id.startsWith('folder:pending:') || id.startsWith('folder:applied:');
  }

  isFolderOnly(item: { id?: string; submission_type?: string } | null | undefined): boolean {
    return (
      item?.submission_type === 'folder_applied' ||
      item?.submission_type === 'folder_only' ||
      (!!item?.id && this.isFolderOnlyId(item.id))
    );
  }

  applyForJob(appId: string, mode: 'assisted' | 'autonomous' = 'assisted'): void {
    this.api.applyForJob(appId, mode).subscribe({
      next: (res) => {
        this.showToast(String(res['message'] || 'Application queued for automation.'), 'success');
        this.loadApplications();
        this.fetchStats().subscribe();
        this.refreshAutomationStatus();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Failed to queue job.', 'error'),
    });
  }

  canBatchQueue(app: ApplicationItem): boolean {
    return !this.isFolderOnly(app) && app.status?.toLowerCase() !== 'applied';
  }

  batchApply(count = 5, mode: 'assisted' | 'autonomous' = 'assisted'): void {
    const rawSelected = this.selectedAppIds();
    const excludedIds = new Set(
      this.applications()
        .filter((a) => !this.canBatchQueue(a))
        .map((a) => a.id),
    );
    const selected = Array.from(rawSelected).filter(
      (id) => !this.isFolderOnlyId(id) && !excludedIds.has(id),
    );
    if (rawSelected.size > 0 && selected.length === 0) {
      this.selectedAppIds.set(new Set());
      return;
    }
    this.api.batchApply(count, mode, selected.length > 0 ? selected : undefined).subscribe({
      next: (res) => {
        this.showToast(String(res['message'] || 'Batch apply started.'), 'success');
        this.selectedAppIds.set(new Set());
        this.loadApplications();
        this.refreshAutomationStatus();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Batch apply failed.', 'error'),
    });
  }

  markDone(app: ApplicationItem): void {
    const current = this.applications().find((a) => a.id === app.id) ?? app;
    this.api
      .markDone(current.id, {
        expected_status: current.status,
        expected_job_state: current.job_state ?? undefined,
        expected_revision: current.state_revision,
      })
      .subscribe({
        next: (res) => {
          this.showToast(String(res['message'] || 'Marked application as applied.'), 'success');
          this.loadApplications();
          this.fetchStats().subscribe();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to mark done.', 'error'),
      });
  }

  deleteApp(appId: string): void {
    if (
      typeof confirm === 'function' &&
      !confirm('Are you sure you want to dismiss this application?')
    ) {
      return;
    }
    this.api.deleteApplication(appId).subscribe({
      next: () => {
        this.trackerUnfilteredTotal.set(null);
        this.showToast('Application removed.', 'info');
        this.loadApplications();
        this.fetchStats().subscribe();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Failed to delete application.', 'error'),
    });
  }

  requeueApp(
    item: Pick<TrackerRecord, 'job_url' | 'id' | 'folder_name' | 'state_revision'> & {
      status?: string;
      submission_type?: string;
    },
  ): void {
    if (this.isLoadingTracker() || this.isTrackerStatusUpdating(item)) return;
    this.api
      .requeue(
        item.job_url,
        item.folder_name || '',
        item.status,
        item.state_revision,
        this.trackerAppId(item),
      )
      .subscribe({
        next: (res) => {
          const count = Number(res['count'] ?? res['requeued_count'] ?? 0);
          if (count > 0) {
            this.showToast(
              String(res['message'] || 'Application added to automation queue.'),
              'success',
            );
          } else {
            this.showToast(
              String(res['message'] || 'Nothing was requeued: no matching application found.'),
              'error',
            );
          }
          this.loadApplications();
          this.loadTracker();
        },
        error: (err) =>
          this.showToast(
            classifyHttpError(err).message || 'Failed to requeue application.',
            'error',
          ),
      });
  }

  queueAllPending(): void {
    if (
      typeof confirm === 'function' &&
      !confirm('Send all pending applications to the automation queue?')
    ) {
      return;
    }
    this.api.batchRequeue({ requeue_all: true, status_filter: 'pending' }).subscribe({
      next: (res) => {
        const count = Number(res['count'] ?? res['requeued_count'] ?? 0);
        if (count > 0) {
          this.showToast(`Enqueued ${count} pending applications.`, 'success');
        } else {
          this.showToast('Nothing was requeued: no pending application matched.', 'error');
        }
        this.loadApplications();
        this.fetchStats().subscribe();
      },
      error: (err) =>
        this.showToast(
          classifyHttpError(err).message || 'Failed to enqueue pending applications.',
          'error',
        ),
    });
  }

  selectAllApplications(): void {
    const ids = this.applications()
      .filter((a) => this.canBatchQueue(a))
      .map((a) => a.id);
    this.selectedAppIds.set(new Set(ids));
  }

  clearAppSelection(): void {
    this.selectedAppIds.set(new Set());
  }

  private opaqueAppId(appId?: string): string | undefined {
    return appId && appId.trim().length > 0 ? appId : undefined;
  }

  private trackerAppId(row: { id?: string; submission_type?: string }): string | undefined {
    return this.isFolderOnly(row) ? undefined : this.opaqueAppId(row.id);
  }

  trackerRowKey(row: TrackerRecord): string {
    const id = this.trackerAppId(row);
    if (id !== undefined) return `id:${id}`;
    return row.folder_name ? `folder:${row.folder_name}` : `url:${row.job_url}`;
  }

  isTrackerStatusUpdating(row: { id?: string; job_url: string }): boolean {
    return this.trackerStatusInFlight.has(this.trackerStatusKey(row.id, row.job_url));
  }

  private trackerRequeueTarget(row: TrackerRecord) {
    return {
      app_id: this.trackerAppId(row),
      job_url: row.job_url,
      folder_name: row.folder_name || '',
      expected_status: row.status,
      expected_revision: row.state_revision,
    };
  }

  private trackerStatusKey(appId?: string, jobUrl = ''): string {
    const id = this.opaqueAppId(appId);
    return id !== undefined ? `id:${id}` : `url:${jobUrl}`;
  }

  private applyInFlightTrackerStatuses(records: TrackerRecord[]): TrackerRecord[] {
    if (this.trackerStatusInFlight.size === 0 && this.trackerStatusPending.size === 0) {
      return records;
    }
    return records.map((r) => {
      const key = this.trackerStatusKey(r.id, r.job_url);
      const active =
        this.trackerStatusPending.get(key)?.status ?? this.trackerStatusInFlight.get(key);
      return active !== undefined && active !== r.status ? { ...r, status: active } : r;
    });
  }

  updateTrackerStatus(
    jobUrl: string,
    status: string,
    options?: { appId?: string; onError?: (restoredStatus?: string) => void },
  ): void {
    const requestedId = this.opaqueAppId(options?.appId);
    const existing =
      requestedId !== undefined
        ? this.trackerRecords().find((r) => r.id === requestedId)
        : this.trackerRecords().find((r) => r.job_url === jobUrl);
    const appId = requestedId ?? this.opaqueAppId(existing?.id);
    const effectiveUrl = jobUrl || existing?.job_url || '';
    if ((!effectiveUrl && !appId) || existing?.submission_type === 'folder_applied') {
      options?.onError?.(existing?.status);
      return;
    }
    const previousStatus = existing?.status;
    if (previousStatus === status) return;
    const key = this.trackerStatusKey(appId, effectiveUrl);
    if (!this.trackerConfirmedStatus.has(key) && previousStatus !== undefined) {
      this.trackerConfirmedStatus.set(key, previousStatus);
    }
    const seq = (this.trackerStatusSeq.get(key) ?? 0) + 1;
    this.trackerStatusSeq.set(key, seq);
    this.trackerRecords.update((list) =>
      list.map((r) =>
        (appId ? r.id === appId : r.job_url === effectiveUrl) ? { ...r, status } : r,
      ),
    );
    const entry = { status, seq, onError: options?.onError };
    if (this.trackerStatusInFlight.has(key)) {
      this.trackerStatusPending.set(key, entry);
      return;
    }
    this.dispatchTrackerStatusUpdate(key, effectiveUrl, appId, entry, previousStatus);
  }

  private refreshAfterTrackerStatus(): void {
    this.loadTracker();
    this.fetchStats().subscribe();
    this.loadApplications();
    this.fetchAutomationFunnel().subscribe();
  }

  private dispatchTrackerStatusUpdate(
    key: string,
    jobUrl: string,
    appId: string | undefined,
    entry: { status: string; seq: number; onError?: (restoredStatus?: string) => void },
    fallbackStatus?: string,
  ): void {
    const epoch = this.trackerStatusEpoch;
    this.trackerStatusInFlight.set(key, entry.status);
    let settled = false;
    const takePending = () => {
      this.trackerStatusInFlight.delete(key);
      const pending = this.trackerStatusPending.get(key);
      this.trackerStatusPending.delete(key);
      return pending;
    };
    const matchesRow = (r: TrackerRecord) => (appId ? r.id === appId : r.job_url === jobUrl);
    this.api.updateTrackerStatus(jobUrl, entry.status, '', appId).subscribe({
      next: () => {
        if (settled || epoch !== this.trackerStatusEpoch) return;
        settled = true;
        const pending = takePending();
        if (pending && pending.status !== entry.status) {
          this.trackerConfirmedStatus.set(key, entry.status);
          this.dispatchTrackerStatusUpdate(key, jobUrl, appId, pending, entry.status);
          return;
        }
        if (!pending && this.trackerStatusSeq.get(key) !== entry.seq) return;
        this.trackerConfirmedStatus.delete(key);
        this.showToast(`Status updated to ${entry.status}.`, 'success');
        this.refreshAfterTrackerStatus();
      },
      error: (err) => {
        if (settled || epoch !== this.trackerStatusEpoch) return;
        settled = true;
        const pending = takePending();
        if (pending) {
          this.dispatchTrackerStatusUpdate(key, jobUrl, appId, pending, fallbackStatus);
          return;
        }
        if (this.trackerStatusSeq.get(key) !== entry.seq) return;
        const restored = this.trackerConfirmedStatus.get(key) ?? fallbackStatus;
        this.trackerConfirmedStatus.delete(key);
        if (restored !== undefined) {
          this.trackerRecords.update((list) =>
            list.map((r) => (matchesRow(r) ? { ...r, status: restored } : r)),
          );
        }
        entry.onError?.(restored);
        this.showToast(classifyHttpError(err).message || 'Failed to update status.', 'error');
        if (!this.authSession.isSessionBlocked()) {
          this.refreshAfterTrackerStatus();
        }
      },
      complete: () => {
        if (settled || epoch !== this.trackerStatusEpoch) return;
        settled = true;
        const pending = takePending();
        if (pending) {
          this.dispatchTrackerStatusUpdate(key, jobUrl, appId, pending, fallbackStatus);
        } else {
          this.trackerConfirmedStatus.delete(key);
        }
      },
    });
  }

  sendSelectedTrackerToQueue(rows?: TrackerRecord[]): void {
    if (this.isTrackerFilterTransitioning() || this.isLoadingTracker()) {
      this.selectedTrackerKeys.set(new Set());
      this.showToast('Wait for the filtered tracker rows to finish loading.', 'info');
      return;
    }
    const selected = this.selectedTrackerKeys();
    const activeFilter = this.trackerFilter().trim().toLowerCase();
    const source = rows ?? this.trackerRecords();
    const items = source
      .filter(
        (r) =>
          selected.has(this.trackerRowKey(r)) &&
          (!activeFilter || (r.status || '').toLowerCase() === activeFilter),
      )
      .map((r) => this.trackerRequeueTarget(r));
    if (items.length === 0) {
      this.selectedTrackerKeys.set(new Set());
      this.showToast('No visible selected applications to queue.', 'warning');
      return;
    }
    this.api.batchRequeue({ items }).subscribe({
      next: (res) => {
        const count = Number(res['count'] ?? res['requeued_count'] ?? 0);
        this.selectedTrackerKeys.set(new Set());
        this.showToast(
          String(
            res['message'] || (count > 0 ? `Queued ${count} applications.` : 'Nothing was queued.'),
          ),
          count > 0 ? 'success' : 'error',
        );
        this.loadApplications();
        this.loadTracker();
      },
      error: (err) =>
        this.showToast(
          classifyHttpError(err).message || 'Failed to queue selected items.',
          'error',
        ),
    });
  }

  sendAllTrackerToQueue(visibleRecords?: TrackerRecord[], timeRangeLabel = 'All time'): void {
    if (this.isTrackerFilterTransitioning() || this.isLoadingTracker()) {
      this.showToast('Wait for the filtered tracker rows to finish loading.', 'info');
      return;
    }
    const isFilteredByTime = timeRangeLabel !== 'All time';
    const sendExactRows = isFilteredByTime || !this.hasMoreTracker();
    const rows = visibleRecords ?? this.trackerRecords();
    const displayCount = sendExactRows ? rows.length : this.trackerTotal();
    if (displayCount === 0) return;

    const filterDesc = [this.trackerFilter() || 'all statuses', timeRangeLabel].join(', ');
    if (
      typeof confirm === 'function' &&
      !confirm(
        `Are you sure you want to send ${displayCount} applications (${filterDesc}) to the automation queue?`,
      )
    ) {
      return;
    }

    const payload = sendExactRows
      ? {
          items: rows.map((r) => this.trackerRequeueTarget(r)),
        }
      : {
          requeue_all: true,
          status_filter: this.trackerFilter() || undefined,
          exclude_dismissed: true,
        };

    this.api.batchRequeue(payload).subscribe({
      next: (res) => {
        const count = Number(res['count'] ?? res['requeued_count'] ?? 0);
        this.showToast(
          String(
            res['message'] || (count > 0 ? `Queued ${count} applications.` : 'Nothing was queued.'),
          ),
          count > 0 ? 'success' : 'error',
        );
        this.loadApplications();
        this.loadTracker();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Failed to queue tracker items.', 'error'),
    });
  }

  pruneDuplicates(): void {
    if (
      typeof confirm === 'function' &&
      !confirm('Remove duplicate application entries from the queue and database?')
    ) {
      return;
    }
    this.api.pruneDuplicates().subscribe({
      next: (res) => {
        this.trackerUnfilteredTotal.set(null);
        this.showToast(res.message || `Removed ${res.pruned_count} duplicate entries.`, 'success');
        this.loadApplications();
        this.fetchStats().subscribe();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Prune duplicates failed.', 'error'),
    });
  }

  pruneInactive(): void {
    if (
      typeof confirm === 'function' &&
      !confirm('Prune expired or closed jobs from the queue and database?')
    ) {
      return;
    }
    this.isPruningInactive.set(true);
    this.api
      .pruneInactive()
      .pipe(finalize(() => this.isPruningInactive.set(false)))
      .subscribe({
        next: (res) => {
          this.trackerUnfilteredTotal.set(null);
          this.showToast(res.message || `Pruned ${res.pruned_count} inactive jobs.`, 'success');
          this.loadApplications();
          this.fetchStats().subscribe();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Prune inactive failed.', 'error'),
      });
  }

  pruneNonEmea(region = 'EMEA'): void {
    if (
      typeof confirm === 'function' &&
      !confirm(
        `Skip all pending applications whose known location is outside ${region}? Existing notes will be preserved.`,
      )
    ) {
      return;
    }
    this.isPruningRegion.set(true);
    this.api
      .pruneNonEmea(region)
      .pipe(finalize(() => this.isPruningRegion.set(false)))
      .subscribe({
        next: (res) => {
          this.showToast(
            res.message || `Pruned ${res.pruned_count} non-${region} jobs.`,
            'success',
          );
          this.loadApplications();
          this.fetchStats().subscribe();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Prune by region failed.', 'error'),
      });
  }

  clearFailed(): void {
    if (
      typeof confirm === 'function' &&
      !confirm('Clear all failed applications from queue and tracker?')
    ) {
      return;
    }
    this.api.clearFailed().subscribe({
      next: (res) => {
        this.trackerUnfilteredTotal.set(null);
        this.showToast(res.message || `Cleared ${res.removed_count} failed items.`, 'info');
        this.loadApplications();
        this.fetchStats().subscribe();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Clear failed error.', 'error'),
    });
  }

  pauseAutomation(): void {
    if (this.otherOperatorHasControl()) {
      this.showToast('Another operator currently holds takeover control.', 'warning');
      return;
    }
    this.api.pauseAutomation().subscribe({
      next: (res) => {
        this.showToast(res.message || 'Automation paused.', 'info');
        this.refreshAutomationStatus();
      },
      error: (err) => this.showToast(classifyHttpError(err).message || 'Failed to pause.', 'error'),
    });
  }

  resumeAutomation(): void {
    this.isResumingAutomation.set(true);
    this.api
      .resumeAutomation()
      .pipe(finalize(() => this.isResumingAutomation.set(false)))
      .subscribe({
        next: (res) => {
          this.showToast(res.message || 'Automation resumed.', 'success');
          this.refreshAutomationStatus();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to resume.', 'error'),
      });
  }

  stopAutomation(): void {
    if (this.otherOperatorHasControl()) {
      this.showToast('Another operator currently holds takeover control.', 'warning');
      return;
    }
    if (
      typeof confirm === 'function' &&
      !confirm('Engage Emergency Stop? All active worker operations will immediately halt.')
    ) {
      return;
    }
    this.isStoppingAutomation.set(true);
    this.api
      .stopAutomation()
      .pipe(finalize(() => this.isStoppingAutomation.set(false)))
      .subscribe({
        next: (res) => {
          this.notifService.isStopped.set(true);
          this.notifService.isPaused.set(true);
          this.showToast(res.message || 'Emergency stop engaged.', 'warning');
          this.refreshAutomationStatus();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to stop.', 'error'),
      });
  }

  clearAutomationState(): void {
    if (
      typeof confirm === 'function' &&
      !confirm(
        'Clear automation state? Recoverable pre-submit jobs return to ready, while submit_intent/verifying jobs remain ambiguous and require explicit outcome resolution. Orphaned browser sessions are closed and emergency stop is cleared.',
      )
    ) {
      return;
    }
    this.isClearingAutomation.set(true);
    this.api
      .clearAutomationState()
      .pipe(finalize(() => this.isClearingAutomation.set(false)))
      .subscribe({
        next: (res) => {
          this.notifService.isStopped.set(false);
          this.notifService.isPaused.set(false);
          this.showToast(res.message || 'Automation state reset.', 'success');
          this.refreshAutomationStatus();
          this.loadApplications();
          this.fetchStats().subscribe();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to reset state.', 'error'),
      });
  }

  skipJob(jobId: string): void {
    if (typeof confirm === 'function' && !confirm(`Skip job ${jobId}?`)) return;
    this.api.skipJob(jobId).subscribe({
      next: (res) => {
        const ok = (res as { skipped?: boolean })?.skipped;
        if (ok === false) {
          this.showToast(res.message || `Job ${jobId} could not be skipped.`, 'error');
          return;
        }
        this.showToast(res.message || 'Job skipped.', 'info');
        this.refreshAutomationStatus();
        this.loadApplications();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Unable to skip job.', 'error'),
    });
  }

  cancelJob(jobId: string): void {
    this.cancelJobModalId.set(jobId);
  }

  dismissCancelJobModal(): void {
    if (this.isCancellingJob()) return;
    this.cancelJobModalId.set(null);
  }

  confirmCancelJob(): void {
    const jobId = this.cancelJobModalId();
    if (!jobId || this.isCancellingJob()) return;
    this.isCancellingJob.set(true);
    this.api
      .cancelJob(jobId)
      .pipe(finalize(() => this.isCancellingJob.set(false)))
      .subscribe({
        next: (res) => {
          this.cancelJobModalId.set(null);
          const ok = (res as { cancelled?: boolean })?.cancelled;
          if (ok === false) {
            this.showToast(res.message || `Job ${jobId} could not be cancelled.`, 'error');
            return;
          }
          this.showToast(res.message || 'Job cancelled.', 'info');
          this.loadApplications();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Unable to cancel job.', 'error'),
      });
  }

  submitVerificationCode(): void {
    const code = this.verificationCodeInput().trim();
    if (!code) return;
    this.api.submitVerificationCode(code).subscribe({
      next: () => {
        this.verificationCodeInput.set('');
        this.showToast('Verification code submitted.', 'success');
        this.refreshAutomationStatus();
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Failed to submit code.', 'error'),
    });
  }

  // --- Modals ---

  openReviewModal(appId: string, jobId?: string | null): void {
    const seq = ++this.reviewModalSeq;
    this.coverLetterSaveSeq += 1;
    this.cvRegenDetailSeq += 1;
    this.isSavingCoverLetter.set(false);
    this.appAutomationJobs.set([]);
    this.appAutomationEvents.set([]);
    this.api.getApplication(appId).subscribe({
      next: (detail) => {
        if (seq !== this.reviewModalSeq) return;
        this.selectedApp.set(detail);
        this.coverLetterDraft.set(detail.cover_letter || '');
        this.notesDraft.set(detail.notes || '');
        if (!this.isFolderOnly(detail)) {
          this.loadAppAutomationHistory(appId, jobId);
        }
      },
      error: (err) => {
        if (seq !== this.reviewModalSeq) return;
        this.showToast(
          classifyHttpError(err).message || 'Unable to open application details.',
          'error',
        );
      },
    });
  }

  loadAppAutomationHistory(appId: string, jobId?: string | null): void {
    if (
      typeof this.api.getApplicationAutomationStatus !== 'function' ||
      typeof this.api.getApplicationAutomationEvents !== 'function'
    ) {
      return;
    }
    this.isLoadingAppHistory.set(true);
    forkJoin([
      this.api.getApplicationAutomationStatus(appId, jobId).pipe(catchError(() => of(null))),
      this.api.getApplicationAutomationEvents(appId, jobId, 0, 30).pipe(catchError(() => of(null))),
    ])
      .pipe(finalize(() => this.isLoadingAppHistory.set(false)))
      .subscribe(([statusRes, eventsRes]) => {
        if (this.selectedApp()?.id !== appId) return;
        this.appAutomationJobs.set(statusRes?.jobs ?? []);
        this.appAutomationEvents.set(eventsRes?.events ?? []);
      });
  }

  closeReviewModal(): void {
    this.reviewModalSeq += 1;
    this.coverLetterSaveSeq += 1;
    this.cvRegenDetailSeq += 1;
    this.isSavingCoverLetter.set(false);
    this.selectedApp.set(null);
  }

  saveCoverLetter(): void {
    const detail = this.selectedApp();
    if (!detail) return;
    const appId = detail.id;
    const submittedText = this.coverLetterDraft();
    const seq = ++this.coverLetterSaveSeq;
    this.isSavingCoverLetter.set(true);
    this.api
      .updateCoverLetter(appId, submittedText)
      .pipe(
        finalize(() => {
          if (seq === this.coverLetterSaveSeq) {
            this.isSavingCoverLetter.set(false);
          }
        }),
      )
      .subscribe({
        next: (res) => {
          const cur = this.selectedApp();
          if (!cur || cur.id !== appId || seq !== this.coverLetterSaveSeq) return;
          this.coverLetterSavedSeq += 1;
          this.cvRegenDetailSeq += 1;
          this.selectedApp.set({ ...cur, cover_letter: submittedText });
          this.showToast(res.message || 'Cover letter saved.', 'success');
        },
        error: (err) => {
          const cur = this.selectedApp();
          if (!cur || cur.id !== appId || seq !== this.coverLetterSaveSeq) return;
          this.showToast(classifyHttpError(err).message || 'Failed to save cover letter.', 'error');
        },
      });
  }

  saveNotes(): void {
    const detail = this.selectedApp();
    if (!detail || this.isSavingNotes() || this.isFolderOnly(detail)) {
      return;
    }
    const appId = detail.id;
    const notes = this.notesDraft();
    this.isSavingNotes.set(true);
    this.api
      .updateApplicationNotes(appId, notes)
      .pipe(finalize(() => this.isSavingNotes.set(false)))
      .subscribe({
        next: (res) => {
          const nextRevision =
            typeof res.state_revision === 'number' ? res.state_revision : undefined;
          const current = this.selectedApp();
          if (current && current.id === appId) {
            this.selectedApp.set({ ...current, notes });
          }
          if (nextRevision !== undefined) {
            this.applications.update((list) =>
              list.map((a) => (a.id === appId ? { ...a, state_revision: nextRevision } : a)),
            );
          }
          this.trackerRecords.update((list) =>
            list.map((r) =>
              r.id === appId
                ? {
                    ...r,
                    notes,
                    ...(nextRevision !== undefined ? { state_revision: nextRevision } : {}),
                  }
                : r,
            ),
          );
          this.showToast(res.message || 'Notes saved.', 'success');
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to save notes.', 'error'),
      });
  }

  regenerateCv(appId: string): void {
    const modalSeq = this.reviewModalSeq;
    const savedSeq = this.coverLetterSavedSeq;
    const selected = this.selectedApp();
    const expectedCoverLetter =
      selected && selected.id === appId ? selected.cover_letter || '' : undefined;
    this.isRegeneratingCv.update((m) => ({ ...m, [appId]: true }));
    this.api
      .regenerateCv(appId, expectedCoverLetter)
      .pipe(finalize(() => this.isRegeneratingCv.update((m) => ({ ...m, [appId]: false }))))
      .subscribe({
        next: (res) => {
          const cur = this.selectedApp();
          if (cur && cur.id === appId && this.reviewModalSeq === modalSeq) {
            const previousBaseline = cur.cover_letter || '';
            const wasDirty = this.coverLetterDraft() !== previousBaseline;
            const savedDuringRegen = this.coverLetterSavedSeq !== savedSeq;
            const nextBaseline = savedDuringRegen
              ? previousBaseline
              : res.cover_letter || previousBaseline;
            this.selectedApp.set({
              ...cur,
              cv_filename: res.cv_filename || cur.cv_filename,
              cv_pdf_url: res.cv_pdf_url || cur.cv_pdf_url,
              cover_letter: nextBaseline,
            });
            if (!wasDirty && !savedDuringRegen && res.cover_letter) {
              this.coverLetterDraft.set(res.cover_letter);
            }
            const expectedCleanDraft = wasDirty || savedDuringRegen ? null : nextBaseline;
            const detailSeq = ++this.cvRegenDetailSeq;
            this.api.getApplication(appId).subscribe({
              next: (freshDetail) => {
                const active = this.selectedApp();
                if (
                  !active ||
                  active.id !== appId ||
                  this.reviewModalSeq !== modalSeq ||
                  this.cvRegenDetailSeq !== detailSeq
                ) {
                  return;
                }
                const stillClean =
                  expectedCleanDraft !== null && this.coverLetterDraft() === expectedCleanDraft;
                this.selectedApp.set(
                  savedDuringRegen
                    ? { ...freshDetail, cover_letter: active.cover_letter }
                    : freshDetail,
                );
                if (stillClean) {
                  this.coverLetterDraft.set(freshDetail.cover_letter || '');
                }
              },
              error: () => {},
            });
          }
          this.showToast(res.message || 'Tailored CV regenerated.', 'success');
          this.loadApplications();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'CV regeneration failed.', 'error'),
      });
  }

  openDiagnostics(target: string, folderRoot?: 'applications' | 'applied'): void {
    if (!target) return;
    const req$ = folderRoot
      ? this.api.getDiagnostics(target, folderRoot)
      : this.api.getDiagnostics(target);
    req$.subscribe({
      next: (data) => {
        this.diagData.set(data);
        this.diagModalOpen.set(true);
      },
      error: (err) =>
        this.showToast(classifyHttpError(err).message || 'Diagnostics not available.', 'warning'),
    });
  }

  openMainResumeModal(): void {
    this.resumeModalOpen.set(true);
    this.resumeViewStatus.set('loading');
    this.resumeViewError.set(null);
    this.api.getMainResume().subscribe({
      next: (raw) => {
        const resume = (raw as { resume?: MainResume }).resume ?? (raw as unknown as MainResume);
        this.mainResume.set(resume);
        this.resumeViewStatus.set('ready');
      },
      error: (err) => {
        this.resumeViewStatus.set('error');
        this.resumeViewError.set(classifyHttpError(err).message || 'Master resume not available.');
      },
    });
  }

  openResolveModal(jobId: string, questionKey = ''): void {
    this.resolveTargetJobId.set(jobId);
    this.resolveAnswerText.set('');
    this.resolveQuestionKey.set(questionKey);
    this.resolveScope.set('global');
    this.resolveModalOpen.set(true);
  }

  submitResolveQuestion(): void {
    const jobId = this.resolveTargetJobId();
    const answer = this.resolveAnswerText().trim();
    const key = this.resolveQuestionKey().trim();
    if (!jobId) return;
    if (answer && !key) {
      this.showToast('Enter a question key for the approved answer.', 'error');
      return;
    }
    this.isResolvingJob.set(true);
    this.api
      .resolveJob(jobId, answer ? 'answer' : 'continue', answer, key, this.resolveScope())
      .pipe(finalize(() => this.isResolvingJob.set(false)))
      .subscribe({
        next: (res) => {
          const ok = (res as { resolved?: boolean })?.resolved;
          if (ok === false) {
            this.showToast(
              res.message || `Job ${jobId} could not be resolved in its current state.`,
              'error',
            );
            return;
          }
          this.resolveModalOpen.set(false);
          this.showToast(res.message || 'Resolution submitted.', 'success');
          this.refreshAutomationStatus();
          this.loadApplications();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Unable to resolve job.', 'error'),
      });
  }

  copyText(text: string, label: string): void {
    if (!text) return;
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      void navigator.clipboard.writeText(text).then(
        () => this.showToast(`${label} copied to clipboard.`, 'success'),
        () => this.showToast(`Unable to copy ${label}.`, 'error'),
      );
    } else {
      this.showToast(`Clipboard unavailable; copy ${label} manually.`, 'warning');
    }
  }

  importBackupFile(file: File): void {
    const formData = new FormData();
    formData.append('file', file);
    this.isImporting.set(true);
    this.api
      .importBackup(formData)
      .pipe(finalize(() => this.isImporting.set(false)))
      .subscribe({
        next: (res) => {
          this.importEpoch += 1;
          this.trackerUnfilteredTotal.set(null);
          this.pendingUnfilteredTracker = false;
          const apps = Number(res['imported_applications'] ?? 0);
          const recs = Number(res['merged_db_records'] ?? 0);
          if (apps === 0 && recs === 0) {
            this.showToast('Import completed with 0 new records.', 'warning');
          } else {
            this.showToast(`Imported ${apps} applications and ${recs} records.`, 'success');
          }
          this.refreshAll();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Backup import failed.', 'error'),
      });
  }

  // --- Utilities ---

  resolveSafeFileUrl(path: string | null | undefined): SafeResourceUrl | null {
    const resolved = resolveFileUrl(path);
    if (!resolved) return null;
    const cached = this.safeUrlCache.get(resolved);
    if (cached) return cached;
    const safe = this.sanitizer.bypassSecurityTrustResourceUrl(resolved);
    this.safeUrlCache.set(resolved, safe);
    return safe;
  }

  getPlatformBadgeClass(platform?: string): string {
    const p = (platform || '').toLowerCase();
    if (p.includes('linkedin')) return 'bg-sky-500/15 text-sky-300 border border-sky-500/30';
    if (p.includes('greenhouse'))
      return 'bg-emerald-500/15 text-emerald-300 border border-emerald-500/30';
    if (p.includes('lever')) return 'bg-violet-500/15 text-violet-300 border border-violet-500/30';
    if (p.includes('bestjobs') || p.includes('ejobs'))
      return 'bg-amber-500/15 text-amber-300 border border-amber-500/30';
    return 'bg-slate-800 text-slate-300 border border-slate-700';
  }

  showToast(message: string, type: 'success' | 'error' | 'info' | 'warning' = 'info'): void {
    this.toast.set({ visible: true, message, type });
    if (this.toastTimerId) clearTimeout(this.toastTimerId);
    this.toastTimerId = setTimeout(() => {
      this.toast.update((t) => ({ ...t, visible: false }));
    }, 4500);
  }
}
