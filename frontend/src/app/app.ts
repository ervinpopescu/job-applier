import {
  Component,
  type ElementRef,
  type OnDestroy,
  type OnInit,
  HostListener,
  ViewChild,
  computed,
  inject,
  signal,
} from '@angular/core';
import { CommonModule } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { DomSanitizer, type SafeResourceUrl } from '@angular/platform-browser';
import { firstValueFrom, type Observable, forkJoin, of } from 'rxjs';
import { catchError, switchMap, tap } from 'rxjs/operators';
import { IconComponent } from './components/icon.component';
import { ApiService, resolveFileUrl } from './services/api.service';
import {
  type AppFilterCounts,
  type ApplicationDetail,
  type ApplicationItem,
  type MainResume,
  type MainResumeResponse,
  type AuthStatusReport,
  type AutomationEvent,
  type AutomationFunnel,
  type AutomationJobStatus,
  type AutomationStatus,
  type CandidateProfile,
  type ClassifiedError,
  type PipelineStatus,
  type ResourceKey,
  type ResourceState,
  type ResourceStateStatus,
  type TakeoverStatus,
  type ToastNotification,
  type TrackerRecord,
  type TrackerStats,
  classifyHttpError,
} from './models/types';
import { NotificationService } from './services/notification.service';
import {
  VncClientService,
  type RfbConnectionEvent,
  type RfbLike,
} from './services/vnc-client.service';

const RETRY_BACKOFF_STEPS = [5, 15, 30];
const VNC_RETRY_DELAYS_MS = [1000, 2000, 5000];
const APP_PAGE_SIZE = 24;
const TRACKER_PAGE_SIZE = 150;
const POLL_ACTIVE_MS = 2000;
const POLL_IDLE_SSE_MS = 15000;
const POLL_IDLE_FALLBACK_MS = 5000;
const XK_PAGE_UP = 0xff55;
const XK_PAGE_DOWN = 0xff56;
const XK_RETURN = 0xff0d;

@Component({
  selector: 'app-root',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  templateUrl: './app.html',
  styleUrl: './app.css',
})
export class App implements OnInit, OnDestroy {
  api = inject(ApiService);
  notifService = inject(NotificationService);
  private vncClient = inject(VncClientService);
  private sanitizer = inject(DomSanitizer);

  @ViewChild('consoleContainer') consoleContainer?: ElementRef<HTMLDivElement>;
  @ViewChild('moreActionsButton') moreActionsButton?: ElementRef<HTMLButtonElement>;

  private vncDialog?: ElementRef<HTMLDivElement>;
  @ViewChild('vncDialog')
  set vncDialogRef(ref: ElementRef<HTMLDivElement> | undefined) {
    this.vncDialog = ref;
    if (ref && this.vncModalOpen()) {
      queueMicrotask(() => ref.nativeElement.focus({ preventScroll: true }));
    }
  }

  @ViewChild('vncTarget')
  set vncTargetRef(ref: ElementRef<HTMLDivElement> | undefined) {
    this.vncTarget = ref;
    if (ref && this.vncModalOpen()) {
      queueMicrotask(() => this.connectRfb());
    }
  }

  // Tabs
  activeTab = signal<
    'applications' | 'metrics' | 'scraper' | 'console' | 'profile' | 'queue' | 'tracker'
  >('applications');

  // Core Data Signals
  stats = signal<TrackerStats | null>(null);
  automationFunnel = signal<AutomationFunnel | null>(null);
  applications = signal<ApplicationItem[]>([]);
  applicationsTotal = signal(0);
  isLoadingMoreApps = signal(false);
  private appsRequest = 0;
  private appsVersion: string | null = null;
  hasMoreApplications = computed(
    () => this.applications().length < this.applicationsTotal(),
  );
  private appsQueryKey = computed(() => JSON.stringify([this.appFilter(), this.searchQuery()]));
  // Query of the rows on screen. Load More may only extend the active query.
  private loadedAppsKey = signal<string | null>(null);
  canLoadMoreApplications = computed(
    () =>
      this.hasMoreApplications() &&
      !this.isLoadingMoreApps() &&
      this.resourceStates().applications.status !== 'loading' &&
      this.loadedAppsKey() === this.appsQueryKey(),
  );
  appFilter = signal<'all' | 'queued' | 'action_required' | 'pending' | 'applied' | 'skipped'>(
    'all',
  );
  appFilterCounts = signal<AppFilterCounts>({
    all: 0,
    queued: 0,
    action_required: 0,
    pending: 0,
    applied: 0,
    skipped: 0,
    failed: 0,
  });

  // Unified Applications Multi-Selection
  selectedAppIds = signal<Set<string>>(new Set());
  selectedAppCount = computed(() => this.selectedAppIds().size);
  isAllAppsSelected = computed(() => {
    const apps = this.applications();
    if (apps.length === 0) return false;
    const selected = this.selectedAppIds();
    return apps.every((a) => selected.has(a.id));
  });
  selectedApp = signal<ApplicationDetail | null>(null);
  trackerRecords = signal<TrackerRecord[]>([]);
  trackerTotal = signal(0);
  isLoadingMoreTracker = signal(false);
  private trackerRequest = 0;
  private trackerVersion: string | null = null;
  hasMoreTracker = computed(() => this.trackerRecords().length < this.trackerTotal());
  private loadedTrackerKey = signal<string | null>(null);
  canLoadMoreTracker = computed(
    () =>
      this.hasMoreTracker() &&
      !this.isLoadingMoreTracker() &&
      this.resourceStates().tracker.status !== 'loading' &&
      this.loadedTrackerKey() === this.trackerFilter(),
  );
  private trackerLoaded = false;
  private profileLoaded = false;
  pipelineStatus = signal<PipelineStatus | null>(null);
  automationStatus = signal<AutomationStatus | null>(null);
  profile = signal<CandidateProfile | null>(null);
  authStatus = signal<AuthStatusReport | null>(null);

  // Takeover & noVNC Viewer State
  vncModalOpen = signal(false);
  activeTakeoverJobId = signal<string | null>(null);
  takeoverStatus = signal<TakeoverStatus | null>(null);
  takeoverCountdown = signal(300);
  isClaimingTakeover = signal(false);
  isReleasingTakeover = signal(false);
  isResumingTakeover = signal(false);
  isReopeningAuth = signal(false);
  vncMode = signal<'pan' | 'fit'>('fit');
  vncModeManuallySelected = signal(false);
  vncConnection = signal<
    'idle' | 'connecting' | 'connected' | 'reconnecting' | 'disconnected' | 'error'
  >('idle');
  vncError = signal<string | null>(null);
  vncClaimError = signal<string | null>(null);
  vncRetryCount = signal(0);
  vncInputText = signal('');
  vncKeyboardOpen = signal(false);
  vncViewportHeight = signal<number | null>(null);
  private vncTarget?: ElementRef<HTMLDivElement>;
  private rfb?: RfbLike;
  private vncPreviouslyFocused?: HTMLElement;
  private vncVisualViewport?: VisualViewport;
  private vncRetryTimerId: ReturnType<typeof setTimeout> | null = null;
  private vncIntentionalDisconnect = false;
  private vncSecurityFailure = false;
  private vncCredentials: { password: string } | null = null;
  private vncCredentialsRequest: Promise<{ password: string }> | null = null;
  private vncConnecting = false;
  private takeoverInputRevoked = false;
  private takeoverEpoch = 0;
  private takeoverStatusRequest = 0;
  private takeoverRenewRequest = 0;
  private takeoverTimerId: ReturnType<typeof setInterval> | null = null;
  private takeoverRenewTimerId: ReturnType<typeof setInterval> | null = null;
  takeoverStatusUnknown = signal(false);
  takeoverStatusError = signal<string | null>(null);

  // Queue & Automation Runtime Controls
  isPausingAutomation = signal(false);
  isResumingAutomation = signal(false);
  isStoppingAutomation = signal(false);
  isClearingAutomationState = signal(false);

  // Responsive overflow menu
  moreActionsOpen = signal(false);
  private safeFileUrlCache = new Map<string, SafeResourceUrl>();

  // Per-application durable automation history. Event messages are sanitized by the API;
  // the UI renders only plain text fields and never interprets event details as HTML.
  automationHistoryOpen = signal<Record<string, boolean>>({});
  automationHistory = signal<
    Record<
      string,
      {
        jobs: AutomationJobStatus[];
        events: AutomationEvent[];
        nextAfter: number;
        hasMore: boolean;
        loading: boolean;
        error: string | null;
      }
    >
  >({});

  // Main resume viewer
  resumeModalOpen = signal(false);
  mainResume = signal<MainResume | null>(null);
  resumeViewStatus = signal<'idle' | 'loading' | 'stale' | 'generating' | 'ready' | 'error'>(
    'idle',
  );
  resumeArtifactUrl = signal<string | null>(null);
  resumeArtifactDownloadUrl = signal<string | null>(null);
  resumeViewerMode = signal<'structured' | 'preview'>('structured');
  resumeViewError = signal<string | null>(null);
  private resumePollTimerId: ReturnType<typeof setInterval> | null = null;
  private resumePollAttempts = 0;

  // Notifications Drawer & Settings Modal
  notificationsDrawerOpen = signal(false);
  notifSettingsModalOpen = signal(false);

  // Exception Resolution Modal
  resolveModalOpen = signal(false);
  resolveJobId = signal('');
  resolveQuestionKey = signal('');
  resolveAnswerValue = signal('');
  resolveApprovedScope = signal<string>('global');
  isResolvingJob = signal(false);

  // Per-Resource State Tracking
  resourceStates = signal<Record<ResourceKey, ResourceState>>({
    stats: { status: 'idle', error: null, lastSuccess: null },
    applications: { status: 'idle', error: null, lastSuccess: null },
    tracker: { status: 'idle', error: null, lastSuccess: null },
    profile: { status: 'idle', error: null, lastSuccess: null },
    auth: { status: 'idle', error: null, lastSuccess: null },
    pipeline: { status: 'idle', error: null, lastSuccess: null },
    automation: { status: 'idle', error: null, lastSuccess: null },
  });

  // Degraded Mode & Recovery
  retryAttempt = signal(1);
  retryCountdown = signal(5);
  isRetrying = signal(false);
  isImporting = signal(false);

  private pollIntervalId: ReturnType<typeof setTimeout> | null = null;
  private destroyed = false;
  private readonly onVisibilityChange = () => {
    if (this.destroyed || typeof document === 'undefined') return;
    if (document.visibilityState === 'visible') {
      this.refreshPoll();
      this.scheduleNextPoll();
    } else if (this.pollIntervalId) {
      clearTimeout(this.pollIntervalId);
      this.pollIntervalId = null;
    }
  };
  private countdownTimerId: ReturnType<typeof setInterval> | null = null;

  // Modals & Banners
  authModalOpen = signal(false);
  diagModalOpen = signal(false);
  diagData = signal<Record<string, unknown> | null>(null);
  toast = signal<ToastNotification>({
    visible: false,
    message: '',
    type: 'success',
  });

  // Filters & State
  searchQuery = signal('');
  trackerFilter = signal('');
  sortColumn = signal<string>('timestamp');
  sortAsc = signal(false);
  verificationCode = signal('');

  // Tracker Multi-Selection
  selectedTrackerUrls = signal<Set<string>>(new Set());
  selectedTrackerCount = computed(() => this.selectedTrackerUrls().size);
  isAllTrackerSelected = computed(() => {
    const records = this.filteredTrackerRecords();
    if (records.length === 0) return false;
    const selected = this.selectedTrackerUrls();
    return records.every((r) => r.job_url && selected.has(r.job_url));
  });

  // Scraper Form
  scraperTerms = signal(
    'Software Engineer, Solutions Architect, DevOps Engineer, Cloud Architect, Python Dev',
  );
  scraperLocations = signal('Bucharest');
  scraperLimit = signal(20);
  scraperRemote = signal(false);
  scraperRegion = signal('EMEA');
  scraperCountries = signal('');
  scraperAutoApply = signal(false);
  scraperSites = signal<string[]>([
    'linkedin',
    'indeed',
    'ejobs',
    'bestjobs',
    'hipo',
    'undelucram',
    'jooble',
    'google',
    'greenhouse',
    'lever',
    'remote',
    'glassdoor',
  ]);

  // Console Filters
  consoleCategory = signal('');
  consoleLevel = signal('');
  consoleAutoScroll = signal(true);

  // Activity spinners
  isLoading = signal(false);
  isFunnelLoading = signal(false);
  funnelError = signal<string | null>(null);
  isBatchRunning = signal(false);
  isApplying = signal<Record<string, boolean>>({});
  isPruning = signal(false);
  isPruningEmea = signal(false);
  isPruningDupes = signal(false);
  isSyncingAuth = signal(false);
  isRegeneratingCv = signal<Record<string, boolean>>({});
  launchingPlatform = signal<string | null>(null);

  // Computed Helpers
  hasDegradedResources = computed(() => {
    return Object.values(this.resourceStates()).some((state) => state.error !== null);
  });

  degradedResourceNames = computed(() => {
    const states = this.resourceStates();
    const names: string[] = [];
    const labels: Record<ResourceKey, string> = {
      stats: 'Statistics',
      applications: 'Queue',
      tracker: 'Tracker',
      profile: 'Profile',
      auth: 'Auth Status',
      pipeline: 'Pipeline',
      automation: 'Automation HUD',
    };
    for (const [key, state] of Object.entries(states) as [ResourceKey, ResourceState][]) {
      if (state.error) {
        names.push(labels[key] || key);
      }
    }
    return names;
  });

  primaryDegradedMessage = computed(() => {
    const states = this.resourceStates();
    const errors = Object.values(states)
      .map((s) => s.error)
      .filter((e): e is ClassifiedError => Boolean(e));

    if (errors.length === 0) return '';
    // Priority order: routing (404), network (0), server (5xx), client
    const routingErr = errors.find((e) => e.category === 'routing');
    if (routingErr) return routingErr.message;
    const networkErr = errors.find((e) => e.category === 'network');
    if (networkErr) return networkErr.message;
    const serverErr = errors.find((e) => e.category === 'server');
    if (serverErr) return serverErr.message;
    return errors[0].message;
  });

  lastAnySuccess = computed(() => {
    const states = this.resourceStates();
    let latest: Date | null = null;
    for (const s of Object.values(states)) {
      if (s.lastSuccess && (!latest || s.lastSuccess > latest)) {
        latest = s.lastSuccess;
      }
    }
    return latest ? latest.toLocaleTimeString() : null;
  });

  // Computed Logs
  filteredLogs = computed(() => {
    const logs = this.pipelineStatus()?.logs || [];
    const cat = this.consoleCategory().toLowerCase();
    const lev = this.consoleLevel().toUpperCase();

    return logs.filter((l) => {
      const matchCat = !cat || (l.category || '').toLowerCase() === cat;
      const matchLev = !lev || (l.level || 'INFO').toUpperCase() === lev;
      return matchCat && matchLev;
    });
  });

  // Filtered & Sorted Tracker Records
  filteredTrackerRecords = computed(() => {
    let records = [...this.trackerRecords()];
    const statusFilter = this.trackerFilter().toLowerCase();
    if (statusFilter) {
      records = records.filter((r) => (r.status || '').toLowerCase() === statusFilter);
    }
    const col = this.sortColumn();
    const asc = this.sortAsc();
    records.sort((a: any, b: any) => {
      const valA = (a[col] || '').toString().toLowerCase();
      const valB = (b[col] || '').toString().toLowerCase();
      return asc ? valA.localeCompare(valB) : valB.localeCompare(valA);
    });
    return records;
  });

  ngOnInit() {
    this.notifService.connectEventStream((msg, type) => this.showToast(msg, type));
    this.loadInitialData();
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', this.onVisibilityChange);
    }
    this.scheduleNextPoll();
  }

  ngOnDestroy() {
    this.destroyed = true;
    this.notifService.disconnectEventStream();
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', this.onVisibilityChange);
    }
    if (this.pollIntervalId) {
      clearTimeout(this.pollIntervalId);
      this.pollIntervalId = null;
    }
    this.stopCountdownTimer();
    if (this.takeoverTimerId) {
      clearInterval(this.takeoverTimerId);
      this.takeoverTimerId = null;
    }
    this.stopTakeoverRenewal();
    this.stopResumePolling();
    this.detachVncVisualViewport();
    this.disconnectRfb();
  }

  selectTab(
    tab: 'applications' | 'metrics' | 'scraper' | 'console' | 'profile' | 'queue' | 'tracker',
  ) {
    this.activeTab.set(tab);
    if ((tab === 'metrics' || tab === 'tracker') && !this.trackerLoaded) {
      this.loadTracker();
    }
    if (tab === 'profile' && !this.profileLoaded) {
      this.loadProfile();
    }
  }

  trackByAppId(_index: number, app: ApplicationItem): string {
    return app.id;
  }

  trackByTrackerRecord(index: number, record: TrackerRecord): string {
    return record.job_url || record.folder_name || String(index);
  }

  private pollIntervalMs(): number {
    const active =
      Boolean(this.automationStatus()?.is_active) ||
      Boolean(this.pipelineStatus()?.is_running) ||
      this.vncModalOpen();
    if (active) return POLL_ACTIVE_MS;
    const sseConnected =
      typeof this.notifService.streamConnected === 'function' &&
      this.notifService.streamConnected();
    return sseConnected ? POLL_IDLE_SSE_MS : POLL_IDLE_FALLBACK_MS;
  }

  private scheduleNextPoll() {
    if (this.destroyed) return;
    if (this.pollIntervalId) {
      clearTimeout(this.pollIntervalId);
      this.pollIntervalId = null;
    }
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') {
      return;
    }
    this.pollIntervalId = setTimeout(() => {
      this.pollIntervalId = null;
      if (this.destroyed) return;
      if (typeof document === 'undefined' || document.visibilityState !== 'hidden') {
        this.refreshPoll();
        if (this.vncModalOpen()) this.refreshTakeoverStatus();
      }
      this.scheduleNextPoll();
    }, this.pollIntervalMs());
  }

  setResourceStatus(
    key: ResourceKey,
    status: ResourceStateStatus,
    error: ClassifiedError | null = null,
    updateSuccessTime = false,
  ) {
    this.resourceStates.update((states) => ({
      ...states,
      [key]: {
        status,
        error: status === 'loading' ? states[key].error : error,
        lastSuccess: updateSuccessTime ? new Date() : states[key].lastSuccess,
      },
    }));

    if (status === 'error' && !this.isRetrying()) {
      this.startCountdownTimer();
    } else if (status === 'ready') {
      this.checkClearDegraded();
    }
  }

  private checkClearDegraded() {
    const states = this.resourceStates();
    const hasAnyError = Object.values(states).some((state) => state.error !== null);
    if (!hasAnyError) {
      this.stopCountdownTimer();
      this.retryAttempt.set(1);
    }
  }

  private startCountdownTimer() {
    if (this.countdownTimerId) return;

    const stepIndex = Math.min(this.retryAttempt() - 1, RETRY_BACKOFF_STEPS.length - 1);
    const delaySec = RETRY_BACKOFF_STEPS[Math.max(0, stepIndex)];
    this.retryCountdown.set(delaySec);

    this.countdownTimerId = setInterval(() => {
      const current = this.retryCountdown();
      if (current <= 1) {
        this.stopCountdownTimer();
        this.retryFailedResources();
      } else {
        this.retryCountdown.set(current - 1);
      }
    }, 1000);
  }

  private stopCountdownTimer() {
    if (this.countdownTimerId) {
      clearInterval(this.countdownTimerId);
      this.countdownTimerId = null;
    }
  }

  /**
   * Loads all initial dashboard data in parallel.
   * Keeps `isLoading` true until all initial calls settle.
   * Preserves previously loaded data on failures and tracks per-resource error state.
   */
  async loadInitialData(): Promise<void> {
    this.isLoading.set(true);

    const tab = this.activeTab();
    const observables = [
      this.fetchStats(),
      this.fetchApplications(),
      ...(typeof this.api.getAutomationFunnel === 'function' ? [this.fetchAutomationFunnel()] : []),
      ...(tab === 'metrics' || tab === 'tracker' ? [this.fetchTracker()] : []),
      ...(tab === 'profile' ? [this.fetchProfile()] : []),
      this.fetchAuthStatus(),
    ];

    return new Promise((resolve) => {
      forkJoin(observables).subscribe({
        next: () => {
          this.isLoading.set(false);
          resolve();
        },
        error: () => {
          this.isLoading.set(false);
          resolve();
        },
      });
    });
  }

  /**
   * Manual or automatic retry of all degraded resources.
   * Resets retry countdown and triggers fetches for failed items.
   */
  async retryFailedResources(): Promise<void> {
    if (this.isRetrying()) return;
    this.isRetrying.set(true);
    this.stopCountdownTimer();

    const states = this.resourceStates();
    const tasks: Observable<unknown>[] = [];

    if (states.stats.error) tasks.push(this.fetchStats());
    if (states.applications.error) tasks.push(this.fetchApplications());
    if (states.tracker.error) tasks.push(this.fetchTracker());
    if (states.profile.error) tasks.push(this.fetchProfile());
    if (states.auth.error) tasks.push(this.fetchAuthStatus());
    if (states.pipeline.error) tasks.push(this.fetchPipelineStatus());
    if (states.automation.error) tasks.push(this.fetchAutomationStatus());
    if (this.funnelError()) tasks.push(this.fetchAutomationFunnel());

    if (tasks.length === 0) {
      // If none specifically marked error, refresh all core
      tasks.push(
        this.fetchStats(),
        this.fetchApplications(),
        this.fetchTracker(),
        this.fetchProfile(),
        this.fetchAuthStatus(),
        ...(typeof this.api.getAutomationFunnel === 'function'
          ? [this.fetchAutomationFunnel()]
          : []),
      );
    }

    return new Promise((resolve) => {
      forkJoin(tasks).subscribe({
        next: () => {
          this.isRetrying.set(false);
          const stillFailing = Object.values(this.resourceStates()).some(
            (state) => state.error !== null,
          );
          if (stillFailing) {
            this.retryAttempt.update((a) => Math.min(a + 1, RETRY_BACKOFF_STEPS.length));
            this.stopCountdownTimer();
            this.startCountdownTimer();
          } else {
            this.retryAttempt.set(1);
          }
          resolve();
        },
        error: () => {
          this.isRetrying.set(false);
          this.retryAttempt.update((a) => Math.min(a + 1, RETRY_BACKOFF_STEPS.length));
          this.stopCountdownTimer();
          this.startCountdownTimer();
          resolve();
        },
      });
    });
  }

  fetchStats() {
    this.setResourceStatus('stats', 'loading');
    return this.api.getStats().pipe(
      tap((data) => {
        this.stats.set(data);
        this.setResourceStatus('stats', 'ready', null, true);
      }),
      catchError((err) => {
        this.setResourceStatus('stats', 'error', classifyHttpError(err, '/api/stats'));
        return of(null);
      }),
    );
  }

  loadStats() {
    this.fetchStats().subscribe();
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

  loadAutomationFunnel() {
    if (typeof this.api.getAutomationFunnel === 'function') {
      this.fetchAutomationFunnel().subscribe();
    }
  }

  fetchApplications(append = false) {
    const search = this.searchQuery();
    const filter = this.appFilter();
    const queryKey = this.appsQueryKey();
    // Only the newest request for the active query key may write.
    const request = ++this.appsRequest;
    const offset = append ? this.applications().length : 0;
    const expectedVersion = append ? this.appsVersion : null;
    this.isLoadingMoreApps.set(append);
    if (!append) this.setResourceStatus('applications', 'loading');

    const acceptsResponse = () => {
      if (request !== this.appsRequest) return false;
      if (queryKey === this.appsQueryKey()) return true;
      this.isLoadingMoreApps.set(false);
      return false;
    };

    const applyPage = (
      data: {
        items?: ApplicationItem[];
        total?: number;
        counts?: AppFilterCounts;
        version?: string;
      },
      isAppend: boolean,
    ) => {
      const items = data.items || [];
      if (isAppend) {
        const seen = new Set(this.applications().map((item) => item.id));
        this.applications.update((existing) => [
          ...existing,
          ...items.filter((item) => !seen.has(item.id)),
        ]);
      } else {
        this.applications.set(items);
      }
      this.loadedAppsKey.set(queryKey);
      this.appsVersion = data.version ?? null;
      this.isLoadingMoreApps.set(false);
      this.applicationsTotal.set(typeof data.total === 'number' ? data.total : items.length);
      if (data.counts) {
        this.appFilterCounts.set(data.counts);
      }
      this.setResourceStatus('applications', 'ready', null, true);
    };

    return this.api.getApplications(search, APP_PAGE_SIZE, offset, undefined, filter).pipe(
      switchMap((data) => {
        if (!acceptsResponse()) return of(null);
        const nextVersion = data.version ?? null;
        if (
          append &&
          expectedVersion !== null &&
          nextVersion !== null &&
          nextVersion !== expectedVersion
        ) {
          return this.api.getApplications(search, APP_PAGE_SIZE, 0, undefined, filter).pipe(
            tap((fresh) => {
              if (acceptsResponse()) applyPage(fresh, false);
            }),
          );
        }
        applyPage(data, append);
        return of(data);
      }),
      catchError((err) => {
        if (!acceptsResponse()) return of(null);
        this.isLoadingMoreApps.set(false);
        this.setResourceStatus(
          'applications',
          'error',
          classifyHttpError(err, '/api/applications'),
        );
        return of(null);
      }),
    );
  }

  loadApplications() {
    this.fetchApplications().subscribe();
  }

  loadMoreApplications() {
    if (!this.canLoadMoreApplications()) return;
    this.fetchApplications(true).subscribe();
  }

  setAppFilter(filter: 'all' | 'queued' | 'action_required' | 'pending' | 'applied' | 'skipped') {
    this.appFilter.set(filter);
    this.selectedAppIds.set(new Set());
    this.loadApplications();
  }

  toggleSelectAllApps() {
    if (this.isAllAppsSelected()) {
      this.selectedAppIds.set(new Set());
    } else {
      this.selectedAppIds.set(new Set(this.applications().map((a) => a.id)));
    }
  }

  toggleAppSelection(appId: string, event?: Event) {
    if (event) {
      event.stopPropagation();
    }
    this.selectedAppIds.update((current) => {
      const next = new Set(current);
      if (next.has(appId)) {
        next.delete(appId);
      } else {
        next.add(appId);
      }
      return next;
    });
  }

  isAppSelected(appId: string): boolean {
    return this.selectedAppIds().has(appId);
  }

  queueSelectedApps() {
    const ids = Array.from(this.selectedAppIds());
    if (ids.length === 0) return;
    this.api.batchApply(ids.length, 'assisted', ids).subscribe({
      next: (res) => {
        const queued = Number(res?.['queued_count'] ?? ids.length);
        const skipped = (res?.['skipped'] as unknown[] | undefined)?.length ?? 0;
        this.showToast(
          skipped
            ? `Enqueued ${queued} selected applications, skipped ${skipped} not verified as active.`
            : `Enqueued ${queued} selected applications!`,
          skipped ? 'warning' : 'success',
        );
        this.selectedAppIds.set(new Set());
        this.loadApplications();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(
          classifyHttpError(err).message || 'Failed to enqueue selected applications.',
          'error',
        );
      },
    });
  }

  queueAllPending() {
    this.api.batchRequeue({ requeue_all: true, status_filter: 'pending' }).subscribe({
      next: (res) => {
        const count = Number(res?.['count'] ?? 0);
        if (count > 0) {
          this.showToast(`Enqueued ${count} pending applications!`, 'success');
        } else {
          this.showToast('Nothing was requeued: no pending application matched.', 'error');
        }
        this.loadApplications();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(err?.message || 'Failed to enqueue pending applications.', 'error');
      },
    });
  }

  exportCsv() {
    const url = this.api.getTrackerExportCsvUrl();
    const link = document.createElement('a');
    link.href = url;
    link.setAttribute('download', 'applications_tracker.csv');
    document.body.appendChild(link);
    link.click();
    document.body.removeChild(link);
  }

  isAppCancellable(app: ApplicationItem): boolean {
    return (
      Boolean(app.job_id) &&
      ['ready', 'claimed', 'navigating', 'filling', 'validating', 'retry_wait'].includes(
        (app.job_state || app.automation_state || '').toLowerCase(),
      )
    );
  }

  toggleQueueApp(app: ApplicationItem, event?: Event) {
    if (event) event.stopPropagation();
    const isQueued = this.isAppCancellable(app);

    if (isQueued && app.job_id) {
      this.api.cancelJob(app.job_id).subscribe({
        next: () => {
          this.showToast(`Cancelled queue job for ${app.company}.`, 'info');
          this.loadApplications();
          this.loadStats();
        },
        error: (err) => this.showToast(err?.message || 'Failed to cancel job', 'error'),
      });
    } else {
      this.api.batchApply(1, 'assisted', [app.id]).subscribe({
        next: () => {
          this.showToast(`Enqueued ${app.company} to automation queue!`, 'success');
          this.loadApplications();
          this.loadStats();
        },
        error: (err) => this.showToast(err?.message || 'Failed to enqueue application', 'error'),
      });
    }
  }

  openTakeoverForJob(jobId?: string | null, event?: Event) {
    if (event) event.stopPropagation();
    this.activeTakeoverJobId.set(jobId || null);
    this.openTakeoverModal();
  }

  appQueueStatusLabel(app: ApplicationItem): string {
    const state = (app.job_state || app.automation_state || '').toLowerCase();
    if (!state || state === 'none') return 'Not Queued';
    if (state === 'ready') return 'Ready in Queue';
    if (['claimed', 'navigating', 'filling', 'validating', 'submit_intent'].includes(state))
      return 'Running';
    if (['auth_required', 'mfa_required', 'captcha_required'].includes(state))
      return 'Login Required';
    if (state === 'manual_takeover') return 'Takeover Active';
    if (state === 'retry_wait') return 'Retrying';
    if (state === 'completed') return 'Completed';
    if (state === 'skipped') return 'Skipped';
    return state.replace(/_/g, ' ');
  }

  appQueueStatusClass(app: ApplicationItem): string {
    const state = (app.job_state || app.automation_state || '').toLowerCase();
    if (!state || state === 'none') return 'bg-slate-900 text-slate-500 border-slate-800';
    if (state === 'ready') return 'bg-teal-950/60 text-teal-300 border-teal-800/80';
    if (['claimed', 'navigating', 'filling', 'validating', 'submit_intent'].includes(state))
      return 'bg-blue-950/60 text-blue-300 border-blue-800/80 animate-pulse';
    if (['auth_required', 'mfa_required', 'captcha_required', 'manual_takeover'].includes(state))
      return 'bg-amber-950/60 text-amber-300 border-amber-800/80 font-bold';
    if (state === 'retry_wait') return 'bg-indigo-950/60 text-indigo-300 border-indigo-800/80';
    if (state === 'completed') return 'bg-emerald-950/60 text-emerald-300 border-emerald-800/80';
    return 'bg-slate-900 text-slate-400 border-slate-800';
  }

  appStatusClass(status?: string): string {
    const st = (status || 'pending').toLowerCase();
    if (st === 'applied') return 'bg-emerald-500/15 text-emerald-400 border-emerald-500/30';
    if (st === 'auto_filled') return 'bg-blue-500/15 text-blue-400 border-blue-500/30';
    if (st === 'failed' || st === 'validation_failed')
      return 'bg-rose-500/15 text-rose-400 border-rose-500/30';
    if (st === 'skipped' || st === 'dismissed')
      return 'bg-slate-800 text-slate-400 border-slate-700';
    return 'bg-amber-500/15 text-amber-400 border-amber-500/30';
  }

  automationStateLabel(app: ApplicationItem): string {
    const state = app.automation_state || app.status;
    if (!state) return 'Not queued';
    return state.replace(/_/g, ' ');
  }

  automationStepLabel(app: ApplicationItem): string {
    const history = this.automationHistory()[app.id];
    const latest = history?.jobs?.[0];
    const step = latest?.step || latest?.state || app.automation_state;
    return step ? step.replace(/_/g, ' ') : 'Awaiting attempt';
  }

  isAutomationHistoryOpen(appId: string): boolean {
    return Boolean(this.automationHistoryOpen()[appId]);
  }

  toggleAutomationHistory(app: ApplicationItem) {
    const open = this.isAutomationHistoryOpen(app.id);
    this.automationHistoryOpen.update((state) => ({ ...state, [app.id]: !open }));
    if (!open && !this.automationHistory()[app.id]) {
      this.loadAutomationHistory(app);
    }
  }

  loadMoreAutomationEvents(app: ApplicationItem) {
    const current = this.automationHistory()[app.id];
    if (!current || current.loading || !current.hasMore) return;
    this.api.getApplicationAutomationEvents(app.id, app.job_id, current.nextAfter, 50).subscribe({
      next: (response) => {
        this.automationHistory.update((state) => ({
          ...state,
          [app.id]: {
            ...current,
            events: [...current.events, ...(response.events || [])],
            nextAfter: response.next_after,
            hasMore: response.has_more,
            loading: false,
          },
        }));
      },
      error: () => {
        this.automationHistory.update((state) => ({
          ...state,
          [app.id]: { ...current, loading: false, error: 'Unable to load more history.' },
        }));
      },
    });
  }

  private loadAutomationHistory(app: ApplicationItem) {
    const empty = {
      jobs: [] as AutomationJobStatus[],
      events: [] as AutomationEvent[],
      nextAfter: 0,
      hasMore: false,
      loading: true,
      error: null as string | null,
    };
    this.automationHistory.update((state) => ({ ...state, [app.id]: empty }));
    forkJoin({
      status: this.api.getApplicationAutomationStatus(app.id, app.job_id),
      events: this.api.getApplicationAutomationEvents(app.id, app.job_id, 0, 50),
    }).subscribe({
      next: (response) => {
        this.automationHistory.update((state) => ({
          ...state,
          [app.id]: {
            jobs: response.status.jobs || [],
            events: response.events.events || [],
            nextAfter: response.events.next_after,
            hasMore: response.events.has_more,
            loading: false,
            error: null,
          },
        }));
      },
      error: () => {
        this.automationHistory.update((state) => ({
          ...state,
          [app.id]: { ...empty, loading: false, error: 'Automation history is unavailable.' },
        }));
      },
    });
  }

  fetchTracker(append = false) {
    const status = this.trackerFilter();
    const request = ++this.trackerRequest;
    const offset = append ? this.trackerRecords().length : 0;
    const expectedVersion = append ? this.trackerVersion : null;
    this.isLoadingMoreTracker.set(append);
    if (!append) this.setResourceStatus('tracker', 'loading');

    const acceptsResponse = () => {
      if (request !== this.trackerRequest) return false;
      if (status === this.trackerFilter()) return true;
      this.isLoadingMoreTracker.set(false);
      return false;
    };

    const applyPage = (
      data: { records?: TrackerRecord[]; total?: number; version?: string },
      isAppend: boolean,
    ) => {
      const records = data.records || [];
      this.trackerLoaded = true;
      if (isAppend) {
        this.trackerRecords.update((existing) => [...existing, ...records]);
      } else {
        this.trackerRecords.set(records);
      }
      this.loadedTrackerKey.set(status);
      this.trackerVersion = data.version ?? null;
      this.isLoadingMoreTracker.set(false);
      this.trackerTotal.set(typeof data.total === 'number' ? data.total : records.length);
      this.setResourceStatus('tracker', 'ready', null, true);
    };

    return this.api.getTracker(status, TRACKER_PAGE_SIZE, offset).pipe(
      switchMap((data) => {
        if (!acceptsResponse()) return of(null);
        const nextVersion = data.version ?? null;
        if (
          append &&
          expectedVersion !== null &&
          nextVersion !== null &&
          nextVersion !== expectedVersion
        ) {
          return this.api.getTracker(status, TRACKER_PAGE_SIZE, 0).pipe(
            tap((fresh) => {
              if (acceptsResponse()) applyPage(fresh, false);
            }),
          );
        }
        applyPage(data, append);
        return of(data);
      }),
      catchError((err) => {
        if (!acceptsResponse()) return of(null);
        this.isLoadingMoreTracker.set(false);
        this.setResourceStatus('tracker', 'error', classifyHttpError(err, '/api/tracker'));
        return of(null);
      }),
    );
  }

  loadTracker() {
    this.fetchTracker().subscribe();
  }

  loadMoreTracker() {
    if (!this.canLoadMoreTracker()) return;
    this.fetchTracker(true).subscribe();
  }

  fetchProfile() {
    this.setResourceStatus('profile', 'loading');
    return this.api.getProfile().pipe(
      tap((data) => {
        this.profileLoaded = true;
        this.profile.set(data);
        this.setResourceStatus('profile', 'ready', null, true);
      }),
      catchError((err) => {
        this.setResourceStatus('profile', 'error', classifyHttpError(err, '/api/profile'));
        return of(null);
      }),
    );
  }

  loadProfile() {
    this.fetchProfile().subscribe();
  }

  fetchAuthStatus() {
    this.setResourceStatus('auth', 'loading');
    return this.api.getAuthStatus().pipe(
      tap((data) => {
        this.authStatus.set(data);
        this.setResourceStatus('auth', 'ready', null, true);
      }),
      catchError((err) => {
        this.setResourceStatus('auth', 'error', classifyHttpError(err, '/api/auth/status'));
        return of(null);
      }),
    );
  }

  checkAuthStatus() {
    this.fetchAuthStatus().subscribe();
  }

  fetchPipelineStatus() {
    this.setResourceStatus('pipeline', 'loading');
    return this.api.getPipelineStatus().pipe(
      tap((data) => {
        this.pipelineStatus.set(data);
        this.setResourceStatus('pipeline', 'ready', null, true);
        if (this.consoleAutoScroll() && this.activeTab() === 'console' && this.consoleContainer) {
          setTimeout(() => {
            const el = this.consoleContainer?.nativeElement;
            if (el) el.scrollTop = el.scrollHeight;
          }, 50);
        }
      }),
      catchError((err) => {
        this.setResourceStatus('pipeline', 'error', classifyHttpError(err, '/api/pipeline/status'));
        return of(null);
      }),
    );
  }

  isAuthenticationWaiting(): boolean {
    return this.automationStatus()?.step === 'auth_required';
  }

  automationBannerTitle(): string {
    if (this.notifService.isStopped()) return 'Automation Stopped (Emergency Stop)';
    if (this.isAuthenticationWaiting()) return 'Waiting for Authentication';
    return 'Automation Paused';
  }

  automationBannerMessage(): string {
    if (this.notifService.isStopped()) {
      return 'Emergency stop engaged. Worker operations halted.';
    }
    if (this.isAuthenticationWaiting()) {
      if (this.automationStatus()?.browser_is_closed || !this.automationStatus()?.browser_active) {
        return 'Authentication is required, but the previous browser closed. Open Browser View and choose Reopen Authentication.';
      }
      return 'Authentication required. Open Browser View and log in; automation remains paused.';
    }
    return 'Automation is paused awaiting operator intervention or safe resume.';
  }

  fetchAutomationStatus() {
    this.setResourceStatus('automation', 'loading');
    return this.api.getAutomationStatus().pipe(
      tap((data) => {
        this.automationStatus.set(data);
        if (data) {
          if (typeof data.is_paused === 'boolean') {
            this.notifService.isPaused.set(data.is_paused);
          }
          if (typeof data.is_stopped === 'boolean') {
            this.notifService.isStopped.set(data.is_stopped);
          }
          if (data.active_job) {
            this.notifService.activeJob.set(data.active_job);
          }
        }
        this.setResourceStatus('automation', 'ready', null, true);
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

  /**
   * Background polling: silently updates healthy resources while failed reads use backoff.
   * Suppresses noisy error toasts to avoid toast storms when polling fails.
   */
  refreshPoll() {
    const states = this.resourceStates();
    if (!states.stats.error) this.loadStats();
    if (!states.pipeline.error) this.fetchPipelineStatus().subscribe();
    if (!states.automation.error) this.fetchAutomationStatus().subscribe();
  }

  resolveFileUrl(url: string | null | undefined): string {
    return resolveFileUrl(url);
  }

  resolveSafeFileUrl(url: string | null | undefined): SafeResourceUrl {
    const resolved = this.resolveFileUrl(url);
    const cached = this.safeFileUrlCache.get(resolved);
    if (cached) return cached;
    const safe = this.sanitizer.bypassSecurityTrustResourceUrl(resolved);
    this.safeFileUrlCache.set(resolved, safe);
    return safe;
  }

  showToast(message: string, type: 'success' | 'error' | 'info' | 'warning' = 'success') {
    this.toast.set({ visible: true, message, type });
    setTimeout(() => {
      this.toast.set({ visible: false, message: '', type: 'success' });
    }, 4500);
  }

  async copyText(text: string | undefined, msg = 'Copied to clipboard!') {
    if (!text || !text.trim()) {
      this.showToast('No text available to copy', 'error');
      return;
    }
    let success = false;
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(text);
        success = true;
      }
    } catch {
      success = false;
    }

    if (!success) {
      try {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.left = '-9999px';
        document.body.append(ta);
        ta.focus();
        ta.select();
        success = document.execCommand('copy');
        ta.remove();
      } catch {
        success = false;
      }
    }

    if (success) {
      this.showToast(msg, 'success');
    } else {
      this.showToast('Failed to copy to clipboard', 'error');
    }
  }

  openReviewModal(appId: string) {
    this.api.getApplication(appId).subscribe({
      next: (data) => this.selectedApp.set(data),
      error: () => this.showToast('Failed to load application details', 'error'),
    });
  }

  closeReviewModal() {
    this.selectedApp.set(null);
  }

  saveCoverLetter() {
    const app = this.selectedApp();
    if (!app) return;
    this.api.updateCoverLetter(app.id, app.cover_letter).subscribe({
      next: () => this.showToast('Cover letter updated successfully!'),
      error: () => this.showToast('Failed to save cover letter', 'error'),
    });
  }

  retriggerCvGeneration(appId: string) {
    this.isRegeneratingCv.update((m) => ({ ...m, [appId]: true }));
    this.showToast('Generating tailored CV with Gemini 3.8-Flash...', 'info');
    this.api.regenerateCv(appId).subscribe({
      next: (res) => {
        this.showToast(res.message || 'CV generated successfully!');
        const current = this.selectedApp();
        if (current && current.id === appId) {
          this.selectedApp.set({
            ...current,
            cv_filename: res.cv_filename,
            cv_pdf_url: res.cv_pdf_url,
            cover_letter: res.cover_letter || current.cover_letter,
          });
        }
        this.loadApplications();
        this.isRegeneratingCv.update((m) => ({ ...m, [appId]: false }));
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to generate CV', 'error');
        this.isRegeneratingCv.update((m) => ({ ...m, [appId]: false }));
      },
    });
  }

  applyForJob(appId: string, mode: 'assisted' | 'autonomous') {
    this.isApplying.update((m) => ({ ...m, [appId]: true }));
    this.api.applyForJob(appId, mode).subscribe({
      next: (res) => {
        this.closeReviewModal();
        this.showToast(String(res?.['message'] ?? 'Queued for an offline preview.'));
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Could not start auto-apply', 'error');
        this.isApplying.update((m) => ({ ...m, [appId]: false }));
      },
    });
  }

  triggerBatchApply() {
    this.isBatchRunning.set(true);
    this.showToast('Queueing the next 5 jobs for offline preview...', 'info');
    this.api.batchApply(5, 'assisted').subscribe({
      next: (res) => {
        this.showToast(String(res?.['message'] ?? 'Applications queued for offline preview.'));
        this.isBatchRunning.set(false);
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to start batch', 'error');
        this.isBatchRunning.set(false);
      },
    });
  }

  markDone(appId: string) {
    const app = this.applications().find((item) => item.id === appId);
    if (!app || app.state_revision === undefined) {
      this.showToast('Application state is out of date; reloading.', 'error');
      this.loadApplications();
      this.loadStats();
      return;
    }
    this.api
      .markDone(appId, {
        expected_status: app.status,
        expected_job_state: app.job_state ?? '',
        expected_revision: app.state_revision,
      })
      .subscribe({
      next: () => {
        this.showToast('Application marked as done and moved to tracker.');
        this.loadApplications();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(
          `Failed to mark application done: ${err?.error?.detail || classifyHttpError(err).message || 'request failed'}`,
          'error',
        );
        this.loadApplications();
        this.loadStats();
      },
    });
  }

  deleteApp(appId: string) {
    if (!confirm('Are you sure you want to dismiss this application?')) return;
    this.api.deleteApplication(appId).subscribe({
      next: () => {
        this.showToast('Application dismissed.');
        this.loadApplications();
        this.loadStats();
      },
    });
  }

  clearFailed() {
    if (!confirm('Clear all failed applications from queue and tracker?')) return;
    this.api.clearFailed().subscribe({
      next: (res) => {
        this.showToast(res.message || 'Cleared failed applications!');
        this.loadApplications();
        this.loadTracker();
        this.loadStats();
      },
    });
  }

  pruneInactive() {
    this.isPruning.set(true);
    this.showToast('Scanning queue to prune expired/closed jobs...', 'info');
    this.api.pruneInactive().subscribe({
      next: (res) => {
        this.showToast(res.message || `Pruned ${res.pruned_count} inactive jobs!`);
        this.loadApplications();
        this.loadStats();
        this.isPruning.set(false);
      },
      error: () => this.isPruning.set(false),
    });
  }

  pruneNonEmea() {
    this.isPruningEmea.set(true);
    this.showToast('Filtering queue strictly for EMEA/Europe positions...', 'info');
    this.api.pruneNonEmea(this.scraperRegion()).subscribe({
      next: (res) => {
        this.showToast(res.message || `Pruned ${res.pruned_count} non-EMEA jobs!`);
        this.loadApplications();
        this.loadStats();
        this.isPruningEmea.set(false);
      },
      error: () => this.isPruningEmea.set(false),
    });
  }

  pruneDuplicates() {
    this.isPruningDupes.set(true);
    this.showToast('Scanning queue for duplicate roles and URLs...', 'info');
    this.api.pruneDuplicates().subscribe({
      next: (res) => {
        this.showToast(res.message || `Pruned ${res.pruned_count} duplicates!`);
        this.loadApplications();
        this.loadStats();
        this.isPruningDupes.set(false);
      },
      error: () => this.isPruningDupes.set(false),
    });
  }

  updateTrackerStatus(jobUrl: string, status: string) {
    this.api.updateTrackerStatus(jobUrl, status).subscribe({
      next: () => {
        this.showToast(`Updated status to ${status}`);
        this.loadTracker();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to update status', 'error');
        this.loadTracker();
      },
    });
  }

  isTrackerSelected(url: string): boolean {
    return this.selectedTrackerUrls().has(url);
  }

  toggleTrackerSelection(url: string, event: Event) {
    const checked = (event.target as HTMLInputElement).checked;
    this.selectedTrackerUrls.update((current) => {
      const next = new Set(current);
      if (checked) {
        next.add(url);
      } else {
        next.delete(url);
      }
      return next;
    });
  }

  toggleSelectAllTracker() {
    const records = this.filteredTrackerRecords();
    if (this.isAllTrackerSelected()) {
      this.selectedTrackerUrls.update((current) => {
        const next = new Set(current);
        for (const r of records) {
          if (r.job_url) {
            next.delete(r.job_url);
          }
        }
        return next;
      });
    } else {
      this.selectedTrackerUrls.update((current) => {
        const next = new Set(current);
        for (const r of records) {
          if (r.job_url) {
            next.add(r.job_url);
          }
        }
        return next;
      });
    }
  }

  sendSelectedToQueue() {
    const selectedUrls = Array.from(this.selectedTrackerUrls());
    if (selectedUrls.length === 0) return;

    const records = this.trackerRecords().filter(
      (r) => r.job_url && selectedUrls.includes(r.job_url),
    );
    const items = records.map((r) => ({
      job_url: r.job_url,
      folder_name: r.folder_name || '',
      expected_status: r.status,
      ...(r.state_revision !== undefined ? { expected_revision: r.state_revision } : {}),
    }));

    this.api.batchRequeue({ items }).subscribe({
      next: (res: any) => {
        const count = res.count ?? items.length;
        this.showToast(`Enqueued ${count} applications to the queue!`, 'success');
        this.selectedTrackerUrls.set(new Set());
        this.loadApplications();
        this.loadTracker();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(
          `Failed to enqueue applications: ${err?.error?.detail || err.message || err}`,
          'error',
        );
      },
    });
  }

  sendAllToQueue() {
    const records = this.filteredTrackerRecords();
    if (records.length === 0) return;

    // With unloaded pages, the server selects the whole filtered set.
    const all = this.hasMoreTracker();
    const count = all ? this.trackerTotal() : records.length;
    const filterDesc = this.trackerFilter()
      ? `with status "${this.trackerFilter()}"`
      : 'currently displayed';
    if (
      !confirm(
        `Are you sure you want to send all ${count} applications (${filterDesc}) to the automation queue?`,
      )
    ) {
      return;
    }

    const items = records.map((r) => ({
      job_url: r.job_url,
      folder_name: r.folder_name || '',
      expected_status: r.status,
      ...(r.state_revision !== undefined ? { expected_revision: r.state_revision } : {}),
    }));

    this.api
      .batchRequeue({
        ...(all ? { exclude_dismissed: true } : { items }),
        requeue_all: all,
        status_filter: this.trackerFilter() || undefined,
      })
      .subscribe({
        next: (res) => {
          const countRes = Number(res?.['count'] ?? 0);
          if (countRes === 0) {
            this.showToast('Nothing was requeued: no matching application.', 'error');
            return;
          }
          this.showToast(`Successfully enqueued ${countRes} applications!`, 'success');
          this.selectedTrackerUrls.set(new Set());
          this.loadApplications();
          this.loadTracker();
          this.loadStats();
        },
        error: (err) => {
          this.showToast(
            `Failed to enqueue applications: ${err?.error?.detail || err.message || err}`,
            'error',
          );
        },
      });
  }

  requeueApp(record: TrackerRecord) {
    if (record.id && record.state_revision === undefined) {
      this.showToast('Tracker row is out of date; reloading.', 'error');
      this.loadTracker();
      return;
    }
    this.api
      .requeue(record.job_url, record.folder_name, record.status, record.state_revision)
      .subscribe({
      next: (res) => {
        if (!res?.['requeued']) {
          this.showToast('Nothing was requeued: no matching application.', 'error');
          return;
        }
        this.showToast('Moved application back to queue!');
        if (record.job_url) {
          this.selectedTrackerUrls.update((s) => {
            const next = new Set(s);
            next.delete(record.job_url);
            return next;
          });
        }
        this.loadApplications();
        this.loadTracker();
        this.loadStats();
      },
      error: (err) => {
        this.showToast(
          `Failed to requeue: ${err?.error?.detail || err?.message || 'request failed'}`,
          'error',
        );
      },
    });
  }

  openDiagnostics(appId: string) {
    this.api.getDiagnostics(appId).subscribe({
      next: (data) => {
        this.diagData.set(data);
        this.diagModalOpen.set(true);
      },
      error: () => this.showToast('Diagnostics not available', 'info'),
    });
  }

  toggleSort(col: string) {
    if (this.sortColumn() === col) {
      this.sortAsc.update((a) => !a);
    } else {
      this.sortColumn.set(col);
      this.sortAsc.set(true);
    }
  }

  toggleSite(site: string) {
    const current = this.scraperSites();
    if (current.includes(site)) {
      this.scraperSites.set(current.filter((s) => s !== site));
    } else {
      this.scraperSites.set([...current, site]);
    }
  }

  startPipeline() {
    const terms = this.scraperTerms()
      .split(',')
      .map((t) => t.trim())
      .filter(Boolean);
    const locations = this.scraperLocations()
      .split(',')
      .map((l) => l.trim())
      .filter(Boolean);
    const countries = this.scraperCountries()
      .split(',')
      .map((c) => c.trim())
      .filter(Boolean);

    this.api
      .runPipeline({
        terms,
        locations,
        limit: this.scraperLimit(),
        sites: this.scraperSites(),
        is_remote: this.scraperRemote(),
        region: this.scraperRegion(),
        countries,
        auto_apply: this.scraperAutoApply(),
      })
      .subscribe({
        next: (res) => {
          const unused = (res?.['unused_settings'] as string[] | undefined) ?? [];
          if (unused.length) {
            this.showToast(`Pipeline started. Not used: ${unused.join(', ')}`, 'warning');
          } else {
            this.showToast('Pipeline started! Switched to Console tab to monitor output.');
          }
          this.activeTab.set('console');
          this.refreshPoll();
        },
        error: (err) =>
          this.showToast(classifyHttpError(err).message || 'Failed to start pipeline', 'error'),
      });
  }

  clearConsoleLogs() {
    this.api.clearLogs().subscribe({
      next: () => this.showToast('Console logs cleared'),
    });
  }

  submitCode() {
    const code = this.verificationCode()?.trim();
    if (!code) return;
    this.api.submitVerificationCode(code).subscribe({
      next: (res: any) => {
        this.showToast(res.message || 'Verification code submitted!', 'success');
        this.verificationCode.set('');
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to submit code', 'error');
      },
    });
  }

  @HostListener('document:keydown.escape')
  onEscapeKey() {
    if (this.vncModalOpen()) {
      this.closeTakeoverModal();
      return;
    }
    if (this.resolveModalOpen()) {
      this.closeResolveModal();
      return;
    }
    if (this.notifSettingsModalOpen()) {
      this.closeNotifSettingsModal();
      return;
    }
    if (this.diagModalOpen()) {
      this.diagModalOpen.set(false);
      return;
    }
    if (this.authModalOpen()) {
      this.authModalOpen.set(false);
      return;
    }
    if (this.resumeModalOpen()) {
      this.closeResumeViewer();
      return;
    }
    if (this.selectedApp()) {
      this.closeReviewModal();
      return;
    }
    if (this.notificationsDrawerOpen()) {
      this.closeNotificationsDrawer();
      return;
    }
    if (this.moreActionsOpen()) {
      this.closeMoreActions(true);
    }
  }

  onVncDialogKeydown(event: KeyboardEvent) {
    if (event.key !== 'Tab' || !this.vncDialog) return;
    const focusable = Array.from(
      this.vncDialog.nativeElement.querySelectorAll<HTMLElement>(
        'button:not([disabled]), textarea:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    );
    if (focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    const activeElement = document.activeElement;
    if (
      event.shiftKey &&
      (activeElement === first || activeElement === this.vncDialog.nativeElement)
    ) {
      event.preventDefault();
      last.focus();
    } else if (
      !event.shiftKey &&
      (activeElement === last || activeElement === this.vncDialog.nativeElement)
    ) {
      event.preventDefault();
      first.focus();
    }
  }

  @HostListener('document:click', ['$event'])
  onDocumentClick(event: MouseEvent) {
    if (!this.moreActionsOpen()) return;
    const target = event.target as Element | null;
    if (!target?.closest('.more-actions')) {
      this.closeMoreActions(true);
    }
  }

  toggleMoreActions() {
    if (this.moreActionsOpen()) {
      this.closeMoreActions(true);
    } else {
      this.moreActionsOpen.set(true);
    }
  }

  closeMoreActions(restoreFocus = false) {
    this.moreActionsOpen.set(false);
    if (restoreFocus) {
      queueMicrotask(() => this.moreActionsButton?.nativeElement.focus());
    }
  }

  openResumeViewer() {
    this.closeMoreActions();
    this.resumeViewerMode.set('structured');
    this.resumeModalOpen.set(true);
    this.loadMainResume();
  }

  openPdfPreview() {
    this.resumeViewerMode.set('preview');
    if (!this.resumeModalOpen()) {
      this.closeMoreActions();
      this.resumeModalOpen.set(true);
      this.loadMainResume();
    }
  }

  setResumeViewerMode(mode: 'structured' | 'preview') {
    this.resumeViewerMode.set(mode);
  }

  closeResumeViewer() {
    this.resumeModalOpen.set(false);
    this.resumeViewerMode.set('structured');
    this.stopResumePolling();
  }

  retryMainResume() {
    this.loadMainResume();
  }

  private loadMainResume() {
    this.stopResumePolling();
    this.resumeViewStatus.set('loading');
    this.resumeViewError.set(null);
    this.api.getMainResume().subscribe({
      next: (response: MainResumeResponse) => {
        this.applyMainResumeResponse(response);
        if (response.status === 'generating' || response.status === 'stale')
          this.startResumePolling();
      },
      error: (err) => {
        this.resumeViewStatus.set('error');
        this.resumeViewError.set(classifyHttpError(err).message || 'Unable to load main resume.');
      },
    });
  }

  private applyMainResumeResponse(response: MainResumeResponse) {
    this.mainResume.set(response.resume);
    this.resumeArtifactUrl.set(
      response.artifact_url ? resolveFileUrl(response.artifact_url) : null,
    );
    let downloadUrl: string | null = null;
    if (response.download_url) {
      downloadUrl = resolveFileUrl(response.download_url);
    } else if (response.artifact_url) {
      downloadUrl = `${resolveFileUrl(response.artifact_url)}?download=true`;
    }
    this.resumeArtifactDownloadUrl.set(downloadUrl);
    this.resumeViewStatus.set(response.status);
    this.resumeViewError.set(response.error);
  }

  private startResumePolling() {
    if (this.resumePollTimerId) return;
    this.resumePollAttempts = 0;
    this.resumePollTimerId = setInterval(() => {
      this.resumePollAttempts += 1;
      if (this.resumePollAttempts > 15) {
        this.stopResumePolling();
        this.resumeViewStatus.set('error');
        this.resumeViewError.set('Resume generation is taking longer than expected. Retry.');
        return;
      }
      this.api.getMainResume().subscribe({
        next: (response) => {
          this.applyMainResumeResponse(response);
          if (response.status !== 'generating' && response.status !== 'stale')
            this.stopResumePolling();
        },
        error: () => {
          this.stopResumePolling();
          this.resumeViewStatus.set('error');
          this.resumeViewError.set('Unable to check resume generation status. Retry.');
        },
      });
    }, 2000);
  }

  private stopResumePolling() {
    if (this.resumePollTimerId) {
      clearInterval(this.resumePollTimerId);
      this.resumePollTimerId = null;
    }
    this.resumePollAttempts = 0;
  }

  openAuthModal() {
    this.closeMoreActions();
    this.checkAuthStatus();
    this.authModalOpen.set(true);
  }

  launchPlatformLogin(platform: string) {
    this.launchingPlatform.set(platform);
    this.api.launchAuthLogin(platform, 180).subscribe({
      next: () => {
        this.showToast(
          `Chrome opened for ${platform.toUpperCase()} on DISPLAY. Complete login in browser!`,
        );
        setTimeout(() => this.launchingPlatform.set(null), 3000);
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to open login', 'error');
        this.launchingPlatform.set(null);
      },
    });
  }

  syncDesktopChrome() {
    this.isSyncingAuth.set(true);
    this.showToast('Importing sessions from desktop Chrome...', 'info');
    this.api.syncDesktopChrome().subscribe({
      next: (res) => {
        this.showToast(`Successfully imported ${res.cookies_merged} cookies!`);
        this.checkAuthStatus();
        this.isSyncingAuth.set(false);
      },
      error: () => this.isSyncingAuth.set(false),
    });
  }

  uploadBackup(event: Event): Promise<void> {
    const input = event.target as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return Promise.resolve();

    const fd = new FormData();
    fd.append('file', file);
    this.isImporting.set(true);
    this.showToast('Importing backup package...', 'info');

    return new Promise((resolve) => {
      this.api.importBackup(fd).subscribe({
        next: async (res) => {
          const report = res['report'] as any;
          const importedApps =
            report?.imported_applications ?? (res['imported_applications'] as number) ?? 0;
          const mergedRecords =
            report?.merged_db_records ?? (res['merged_db_records'] as number) ?? 0;
          const importedApplied =
            report?.imported_applied ?? (res['imported_applied'] as number) ?? 0;

          // Clear search and filter so newly imported applications aren't hidden
          this.searchQuery.set('');
          this.trackerFilter.set('');
          // Off-tab tracker rows belong to the old filter and data; reload on next open.
          this.trackerLoaded = false;
          // Drop a tracker answer that was requested before the import.
          this.trackerRequest++;
          this.isLoadingMoreTracker.set(false);

          try {
            await this.loadInitialData();
            this.isImporting.set(false);

            if (this.hasDegradedResources()) {
              this.showToast(
                `Imported ${importedApps} applications, but dashboard refresh failed. Please click Retry now.`,
                'warning',
              );
              resolve();
              return;
            }

            if (importedApps === 0 && mergedRecords === 0 && importedApplied === 0) {
              this.showToast(
                'Backup package imported, but 0 applications or records were found in the archive.',
                'warning',
              );
            } else if (importedApps > 0) {
              this.activeTab.set('applications');
              this.showToast(
                `Successfully imported ${importedApps} applications and ${mergedRecords} records!`,
                'success',
              );
            } else {
              this.activeTab.set('applications');
              this.showToast(`Successfully imported ${mergedRecords} tracker records!`, 'success');
            }
          } catch {
            this.isImporting.set(false);
            this.showToast(
              `Imported ${importedApps} applications, but dashboard refresh failed. Please click Retry now.`,
              'warning',
            );
          }
          resolve();
        },
        error: (err) => {
          this.isImporting.set(false);
          const classified = classifyHttpError(err, '/api/import');
          this.showToast(classified.message || 'Import failed', 'error');
          resolve();
        },
      });

      input.value = '';
    });
  }

  saveProfile() {
    const p = this.profile();
    if (!p) return;
    this.api.updateProfile(p).subscribe({
      next: () => this.showToast('Candidate profile saved successfully!'),
      error: () => this.showToast('Failed to save profile', 'error'),
    });
  }

  // --- Notifications Drawer & Opt-In Controls ---

  openNotificationsDrawer() {
    this.notificationsDrawerOpen.set(true);
    this.notifService.fetchNotifications();
  }

  closeNotificationsDrawer() {
    this.notificationsDrawerOpen.set(false);
  }

  openNotifSettingsModal() {
    this.notifSettingsModalOpen.set(true);
  }

  closeNotifSettingsModal() {
    this.notifSettingsModalOpen.set(false);
  }

  ackNotification(id: number | string) {
    this.notifService.ackNotification(id);
    this.showToast('Notification acknowledged', 'info');
  }

  ackAllNotifications() {
    this.notifService.ackAll();
    this.showToast('All notifications acknowledged', 'info');
  }

  dismissNotification(id: number | string) {
    this.notifService.dismissNotification(id);
    this.showToast('Notification dismissed', 'info');
  }

  clearAllNotifications() {
    this.notifService.clearAll();
    this.showToast('All notifications cleared', 'info');
  }

  // --- Automation Runtime Controls (Pause / Resume / Stop) ---

  runtimeActionEnabled(): boolean {
    const takeover = this.takeoverStatus();
    return !takeover?.is_takeover_active || takeover.is_current_owner;
  }

  pauseAutomation() {
    if (!this.runtimeActionEnabled()) {
      this.showToast('Only the current takeover owner may pause automation.', 'warning');
      return;
    }
    this.isPausingAutomation.set(true);
    this.api.pauseAutomation().subscribe({
      next: () => {
        this.notifService.isPaused.set(true);
        this.showToast('Automation paused. Active browser state preserved.', 'warning');
        this.isPausingAutomation.set(false);
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to pause automation', 'error');
        this.isPausingAutomation.set(false);
      },
    });
  }

  resumeAutomation() {
    this.isResumingAutomation.set(true);
    this.api.resumeAutomation().subscribe({
      next: (res) => {
        this.notifService.isPaused.set(false);
        this.showToast(res.message || 'Automation resumed after safe revalidation!', 'success');
        this.isResumingAutomation.set(false);
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(
          classifyHttpError(err).message || 'Resume rejected: revalidation checks failed',
          'error',
        );
        this.isResumingAutomation.set(false);
      },
    });
  }

  stopAutomation() {
    if (!confirm('Engage Emergency Stop? All active worker operations will immediately halt.'))
      return;
    this.isStoppingAutomation.set(true);
    this.api.stopAutomation().subscribe({
      next: () => {
        this.notifService.isStopped.set(true);
        this.notifService.isPaused.set(true);
        this.showToast('EMERGENCY STOP engaged. All operations halted.', 'error');
        this.isStoppingAutomation.set(false);
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to stop automation', 'error');
        this.isStoppingAutomation.set(false);
      },
    });
  }

  clearAutomationState() {
    if (
      !confirm(
        'Clear automation state? Recoverable pre-submit jobs return to ready, while submit_intent/verifying jobs remain ambiguous and require explicit outcome resolution. Orphaned browser sessions are closed and emergency stop is cleared.',
      )
    )
      return;
    this.isClearingAutomationState.set(true);
    this.api.clearAutomationState().subscribe({
      next: (res) => {
        this.notifService.isStopped.set(false);
        this.notifService.isPaused.set(false);
        this.showToast(res.message || 'Automation state cleared successfully!', 'success');
        this.isClearingAutomationState.set(false);
        this.loadApplications();
        this.loadTracker();
        this.loadStats();
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(
          classifyHttpError(err).message || 'Failed to clear automation state',
          'error',
        );
        this.isClearingAutomationState.set(false);
      },
    });
  }

  // --- Queue Job Actions (Skip / Cancel / Resolve) ---

  skipActiveJob(jobId: string) {
    if (!confirm(`Skip job ${jobId}?`)) return;
    this.api.skipJob(jobId).subscribe({
      next: () => {
        this.showToast(`Job ${jobId} marked as skipped.`);
        this.refreshPoll();
        this.loadApplications();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to skip job', 'error');
      },
    });
  }

  cancelActiveJob(jobId: string) {
    if (!confirm(`Cancel job ${jobId}?`)) return;
    this.api.cancelJob(jobId).subscribe({
      next: () => {
        this.showToast(`Job ${jobId} cancelled.`);
        this.refreshPoll();
        this.loadApplications();
      },
      error: (err) => {
        this.showToast(classifyHttpError(err).message || 'Failed to cancel job', 'error');
      },
    });
  }

  openResolveModal(jobId: string, questionKey = '') {
    this.resolveJobId.set(jobId);
    this.resolveQuestionKey.set(questionKey);
    this.resolveAnswerValue.set('');
    this.resolveApprovedScope.set('global');
    this.resolveModalOpen.set(true);
  }

  closeResolveModal() {
    this.resolveModalOpen.set(false);
  }

  submitResolution() {
    const jid = this.resolveJobId();
    if (!jid) return;
    this.isResolvingJob.set(true);
    this.api
      .resolveJob(
        jid,
        'answer',
        this.resolveAnswerValue(),
        this.resolveQuestionKey(),
        this.resolveApprovedScope(),
      )
      .subscribe({
        next: () => {
          this.showToast(`Job ${jid} resolved with approved answer and requeued!`, 'success');
          this.closeResolveModal();
          this.isResolvingJob.set(false);
          this.refreshPoll();
        },
        error: (err) => {
          this.showToast(classifyHttpError(err).message || 'Failed to resolve job', 'error');
          this.isResolvingJob.set(false);
        },
      });
  }

  // --- noVNC Viewer & Operator Takeover Controls ---

  private takeoverSecondsUntil(expiresAt: string | null | undefined): number | null {
    if (!expiresAt) return null;
    const value = expiresAt.trim();
    // API timestamps with no zone are legacy UTC wall-clock values. Explicit
    // offsets and Z timestamps are passed through for normal Date parsing.
    const hasExplicitTimezone = /(?:Z|[+-]\d{2}(?::?\d{2})?)$/i.test(value);
    const normalized = hasExplicitTimezone ? value : `${value.replace(' ', 'T')}Z`;
    const expires = Date.parse(normalized);
    if (!Number.isFinite(expires)) return null;
    return Math.max(0, Math.ceil((expires - Date.now()) / 1000));
  }

  private formatTakeoverSeconds(seconds: number): string {
    const minutes = Math.floor(seconds / 60);
    const remainder = seconds % 60;
    return `${minutes}:${remainder.toString().padStart(2, '0')}`;
  }

  private syncTakeoverCountdown(status: TakeoverStatus): number | null {
    const remaining = this.takeoverSecondsUntil(status.expires_at);
    if (remaining !== null) this.takeoverCountdown.set(remaining);
    return remaining;
  }

  takeoverLeaseLabel(): string {
    const status = this.takeoverStatus();
    if (!status?.is_takeover_active) return 'Control inactive';
    if (this.takeoverStatusUnknown()) {
      const remaining = this.takeoverSecondsUntil(status.expires_at);
      const expiry =
        remaining === null ? '' : ` · last known expiry ${this.formatTakeoverSeconds(remaining)}`;
      return `Lease status unavailable${expiry}`;
    }
    const serverRemaining = this.takeoverSecondsUntil(status.expires_at);
    const remaining =
      serverRemaining ?? (status.is_current_owner ? this.takeoverCountdown() : null);
    const expiry =
      remaining === null ? '' : ` · expires in ${this.formatTakeoverSeconds(remaining)}`;
    if (!status.is_current_owner) return `Another operator controls this session${expiry}`;
    return `Your control${expiry}`;
  }

  vncTakeoverHint(): string {
    if (this.isClaimingTakeover()) return 'Claiming operator control…';
    if (this.takeoverStatusUnknown()) {
      return (
        this.takeoverStatusError() || 'Lease verification unavailable. Reverify access and retry.'
      );
    }
    if (this.vncClaimError()) return this.vncClaimError() as string;
    const status = this.takeoverStatus();
    if (!status?.is_takeover_active)
      return 'Control is not active. Claim control to enable remote input.';
    if (!status.is_current_owner) return 'Read-only: another operator controls this browser.';
    if (this.vncConnection() === 'error')
      return this.vncError() || 'Connection failed. Retry when ready.';
    if (this.vncConnection() === 'disconnected')
      return 'Disconnected. Retry the remote connection.';
    if (this.vncConnection() === 'reconnecting') return 'Reconnecting to the remote browser…';
    if (this.vncConnection() === 'connecting' || this.vncConnection() === 'idle')
      return 'Connecting to the remote browser…';
    return 'Drag in Touch Navigate to pan. Use the dock to send text or scroll remotely.';
  }

  vncConnectionLabel(): string {
    switch (this.vncConnection()) {
      case 'connecting':
        return 'Connecting';
      case 'connected':
        if (!this.takeoverStatus()?.is_takeover_active) {
          return 'Read-only until takeover is active';
        }
        return this.takeoverStatus()?.is_current_owner
          ? 'Connected'
          : 'Read-only: another operator controls the session';
      case 'reconnecting':
        return `Reconnecting (attempt ${this.vncRetryCount()}/3)`;
      case 'disconnected':
        return 'Disconnected';
      case 'error':
        return this.vncError() || 'Connection error';
      default:
        return 'Waiting to connect';
    }
  }

  takeoverOwnerActionEnabled(): boolean {
    return (
      !this.takeoverStatusUnknown() &&
      !this.takeoverInputRevoked &&
      this.takeoverStatus()?.is_takeover_active === true &&
      this.takeoverStatus()?.is_current_owner === true
    );
  }

  vncInputEnabled(): boolean {
    return this.vncConnection() === 'connected' && this.takeoverOwnerActionEnabled();
  }

  private websocketUrl(): string {
    const path = this.api.resolveUrl('/browser/websockify');
    const base = typeof window === 'undefined' ? 'http://localhost' : window.location.origin;
    const url = new URL(path, base);
    url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
    return url.toString();
  }

  private setVncModeProperties() {
    if (!this.rfb) return;
    if (this.vncMode() === 'pan') {
      this.rfb.scaleViewport = false;
      this.rfb.clipViewport = true;
      this.rfb.dragViewport = true;
    } else {
      this.rfb.dragViewport = false;
      this.rfb.clipViewport = false;
      this.rfb.scaleViewport = true;
    }
    this.rfb.resizeSession = false;
    this.rfb.focusOnClick = true;
    this.rfb.viewOnly = !this.vncInputEnabled();
  }

  private chooseDefaultVncMode() {
    if (!this.vncModeManuallySelected()) this.vncMode.set('fit');
  }

  setVncMode(mode: 'pan' | 'fit') {
    this.vncModeManuallySelected.set(true);
    this.vncMode.set(mode);
    this.setVncModeProperties();
  }

  onVncPointerDown(_event: PointerEvent) {
    if (!this.rfb) return;
    // Keep the event available to noVNC: a tap remains a click, while a moved
    // pointer is interpreted by noVNC as viewport panning in Touch Navigate.
    this.rfb.viewOnly = !this.vncInputEnabled();
    if (this.vncInputEnabled()) this.rfb.focus({ preventScroll: true });
  }

  focusRemote() {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.focus({ preventScroll: true });
  }

  private clearVncRetryTimer() {
    if (this.vncRetryTimerId) {
      clearTimeout(this.vncRetryTimerId);
      this.vncRetryTimerId = null;
    }
  }

  private scheduleVncReconnect() {
    if (this.vncIntentionalDisconnect || this.vncSecurityFailure || !this.vncModalOpen()) return;
    const attempt = this.vncRetryCount();
    if (attempt >= VNC_RETRY_DELAYS_MS.length) {
      this.vncConnection.set('error');
      this.vncError.set('Connection failed after 3 attempts. Retry connection.');
      return;
    }
    this.vncRetryCount.set(attempt + 1);
    this.vncConnection.set('reconnecting');
    this.clearVncRetryTimer();
    this.vncRetryTimerId = setTimeout(() => {
      this.vncRetryTimerId = null;
      this.connectRfb();
    }, VNC_RETRY_DELAYS_MS[attempt]);
  }

  private onRfbConnect = () => {
    this.vncConnection.set('connected');
    this.vncError.set(null);
    this.vncRetryCount.set(0);
    this.setVncModeProperties();
    if (this.vncInputEnabled()) this.rfb?.focus({ preventScroll: true });
  };

  private onRfbDisconnect = (event: RfbConnectionEvent) => {
    const clean = event instanceof CustomEvent ? Boolean(event.detail?.clean) : false;
    this.rfb = undefined;
    if (this.vncIntentionalDisconnect) return;
    if (clean) {
      this.vncConnection.set('disconnected');
      this.vncError.set('Disconnected. Retry connection when ready.');
      return;
    }
    this.scheduleVncReconnect();
  };

  private onRfbSecurityFailure = (event: RfbConnectionEvent) => {
    this.vncSecurityFailure = true;
    const detail = event instanceof CustomEvent ? event.detail : undefined;
    this.vncConnection.set('error');
    this.vncError.set(
      detail?.reason || 'Authentication or VNC security failure. Reauthenticate, then retry.',
    );
    this.setVncModeProperties();
  };

  private async connectRfb() {
    if (
      !this.vncModalOpen() ||
      !this.vncTarget ||
      this.rfb ||
      this.vncRetryTimerId ||
      this.vncConnecting
    )
      return;
    this.vncConnecting = true;
    this.vncIntentionalDisconnect = false;
    this.vncSecurityFailure = false;
    this.vncConnection.set(this.vncRetryCount() ? 'reconnecting' : 'connecting');
    this.vncError.set(null);
    try {
      if (!this.vncCredentials) {
        this.vncCredentialsRequest ??= firstValueFrom(this.api.getVncCredentials());
        const credentials = await this.vncCredentialsRequest;
        this.vncCredentialsRequest = null;
        if (!credentials) throw new Error('VNC credentials were unavailable.');
        if (this.vncIntentionalDisconnect || !this.vncModalOpen() || !this.vncTarget) return;
        this.vncCredentials = { password: credentials.password };
      }
      if (this.vncIntentionalDisconnect || !this.vncModalOpen() || !this.vncTarget) return;
      this.rfb = this.vncClient.create
        ? this.vncClient.create(
            this.vncTarget.nativeElement,
            this.websocketUrl(),
            this.vncCredentials,
          )
        : await this.vncClient.createAsync(
            this.vncTarget.nativeElement,
            this.websocketUrl(),
            this.vncCredentials,
          );
      if (this.vncIntentionalDisconnect || !this.vncModalOpen() || !this.vncTarget) {
        this.rfb?.disconnect();
        this.rfb = undefined;
        return;
      }
      this.rfb.addEventListener('connect', this.onRfbConnect);
      this.rfb.addEventListener('disconnect', this.onRfbDisconnect);
      this.rfb.addEventListener('securityfailure', this.onRfbSecurityFailure);
      this.setVncModeProperties();
    } catch (error) {
      this.vncCredentialsRequest = null;
      this.rfb = undefined;
      this.vncConnection.set('error');
      this.vncError.set(error instanceof Error ? error.message : 'Unable to start VNC connection.');
    } finally {
      this.vncConnecting = false;
    }
  }

  private disconnectRfb() {
    this.vncIntentionalDisconnect = true;
    this.clearVncRetryTimer();
    const client = this.rfb;
    this.rfb = undefined;
    if (client) {
      client.removeEventListener('connect', this.onRfbConnect);
      client.removeEventListener('disconnect', this.onRfbDisconnect);
      client.removeEventListener('securityfailure', this.onRfbSecurityFailure);
      client.disconnect();
    }
    this.vncCredentials = null;
    this.vncCredentialsRequest = null;
    this.vncConnection.set('idle');
  }

  retryVncConnection() {
    if (!this.vncModalOpen() || this.vncConnection() === 'connecting') return;
    this.disconnectRfb();
    this.vncIntentionalDisconnect = false;
    this.vncSecurityFailure = false;
    this.vncRetryCount.set(0);
    this.vncConnection.set('connecting');
    this.connectRfb();
  }

  sendRemotePage(direction: 'up' | 'down') {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.sendKey(
      direction === 'up' ? XK_PAGE_UP : XK_PAGE_DOWN,
      direction === 'up' ? 'PageUp' : 'PageDown',
    );
  }

  pasteTextToRemote() {
    const text = this.vncInputText();
    if (!this.vncInputEnabled() || !this.rfb || !text) return;
    if ([...text].some((character) => (character.codePointAt(0) ?? 0) > 0xff)) {
      this.showToast(
        'This text contains Unicode characters that cannot be sent safely through the remote clipboard. The text was kept for editing.',
        'warning',
      );
      return;
    }
    this.rfb.clipboardPasteFrom(text);
    this.vncInputText.set('');
    // Keep focus in the local textarea so the mobile keyboard stays open for the next field.
  }

  private markTakeoverInactive() {
    this.takeoverInputRevoked = true;
    this.takeoverStatusUnknown.set(false);
    this.takeoverStatusError.set(null);
    this.takeoverStatusRequest += 1;
    this.stopTakeoverRenewal();
    const current = this.takeoverStatus();
    this.takeoverStatus.set({
      status: 'inactive',
      is_takeover_active: false,
      owner: null,
      expires_at: null,
      is_current_owner: false,
      is_paused: current?.is_paused ?? true,
      is_stopped: current?.is_stopped ?? false,
      read_only: true,
    });
    this.stopTakeoverTimer();
    this.setVncModeProperties();
  }

  sendRemoteEnter() {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.sendKey(XK_RETURN, 'Enter');
    this.rfb.focus({ preventScroll: true });
  }

  refreshTakeoverStatus() {
    const epoch = this.takeoverEpoch;
    const request = ++this.takeoverStatusRequest;
    this.api.getTakeoverStatus().subscribe({
      next: (status) => {
        // Ignore responses from before a claim/release/expiry fence, and older
        // requests superseded by a newer poll.
        if (epoch !== this.takeoverEpoch || request !== this.takeoverStatusRequest) return;
        // A locally fenced lease (release, expiry, or claim failure) can only
        // be restored by a subsequent explicit claim, not by an old response.
        if (this.takeoverInputRevoked && !this.takeoverStatusUnknown() && status.is_takeover_active)
          return;

        this.takeoverStatusUnknown.set(false);
        this.takeoverStatusError.set(null);
        this.takeoverStatus.set(status);
        this.syncTakeoverCountdown(status);
        this.takeoverInputRevoked = !status.is_takeover_active;
        this.setVncModeProperties();
        if (status.is_takeover_active) {
          this.startTakeoverTimer();
          if (status.is_current_owner) this.startTakeoverRenewal();
          else this.stopTakeoverRenewal();
        } else {
          this.takeoverCountdown.set(0);
          this.stopTakeoverTimer();
          this.stopTakeoverRenewal();
        }
      },
      error: (err) => {
        if (epoch !== this.takeoverEpoch || request !== this.takeoverStatusRequest) return;
        this.takeoverStatusUnknown.set(true);
        this.takeoverStatusError.set(this.takeoverVerificationError(err));
        this.takeoverInputRevoked = true;
        this.stopTakeoverRenewal();
        // Keep the last known status, owner, expiry, and countdown. Only input
        // is fenced until a fresh authenticated status succeeds.
        this.setVncModeProperties();
      },
    });
  }

  private takeoverVerificationError(err: unknown): string {
    const classified = classifyHttpError(err);
    if (classified.category === 'auth') {
      return 'Access/session verification failed. Reauthenticate, then retry lease verification.';
    }
    return 'Lease status temporarily unavailable. Reverify access and retry.';
  }

  private startTakeoverRenewal() {
    if (
      this.takeoverRenewTimerId ||
      !this.vncModalOpen() ||
      this.takeoverStatusUnknown() ||
      this.takeoverInputRevoked ||
      !this.takeoverStatus()?.is_takeover_active ||
      !this.takeoverStatus()?.is_current_owner
    )
      return;
    this.takeoverRenewTimerId = setInterval(() => this.renewTakeoverLease(), 60_000);
  }

  private stopTakeoverRenewal() {
    if (this.takeoverRenewTimerId) {
      clearInterval(this.takeoverRenewTimerId);
      this.takeoverRenewTimerId = null;
    }
  }

  private renewTakeoverLease() {
    if (
      !this.vncModalOpen() ||
      this.takeoverStatusUnknown() ||
      this.takeoverInputRevoked ||
      !this.takeoverStatus()?.is_takeover_active ||
      !this.takeoverStatus()?.is_current_owner
    ) {
      this.stopTakeoverRenewal();
      return;
    }
    const epoch = this.takeoverEpoch;
    const request = ++this.takeoverRenewRequest;
    this.api.renewTakeover(300).subscribe({
      next: (res) => {
        if (
          epoch !== this.takeoverEpoch ||
          request !== this.takeoverRenewRequest ||
          !this.vncModalOpen() ||
          this.takeoverStatusUnknown() ||
          this.takeoverInputRevoked
        )
          return;
        const current = this.takeoverStatus();
        if (
          !current?.is_takeover_active ||
          !current.is_current_owner ||
          current.owner !== res.owner
        )
          return;
        // Invalidate every status request that started before this renewal.
        // Otherwise a delayed pre-renewal response could overwrite the fresh
        // expiry and revoke the still-valid owner locally.
        this.takeoverEpoch += 1;
        this.takeoverStatusRequest += 1;
        const renewedStatus = { ...current, expires_at: res.expires_at, read_only: false };
        this.takeoverStatus.set(renewedStatus);
        this.takeoverStatusError.set(null);
        this.syncTakeoverCountdown(renewedStatus);
        this.setVncModeProperties();
      },
      error: (err) => {
        if (epoch !== this.takeoverEpoch || request !== this.takeoverRenewRequest) return;
        this.takeoverEpoch += 1;
        this.takeoverInputRevoked = true;
        this.takeoverStatusUnknown.set(true);
        this.takeoverStatusError.set(this.takeoverVerificationError(err));
        this.stopTakeoverRenewal();
        this.setVncModeProperties();
        // The regular status poll is the only recovery path; it is status-only
        // and never claims or reclaims control.
      },
    });
  }

  private startTakeoverTimer() {
    if (this.takeoverTimerId) return;
    this.takeoverTimerId = setInterval(() => {
      if (!this.vncModalOpen()) {
        this.stopTakeoverTimer();
        return;
      }
      const status = this.takeoverStatus();
      const serverRemaining = this.takeoverSecondsUntil(status?.expires_at);
      const current = serverRemaining ?? this.takeoverCountdown();
      if (current <= 1) {
        this.takeoverEpoch += 1;
        this.markTakeoverInactive();
        this.refreshTakeoverStatus();
      } else {
        this.takeoverCountdown.set(current - 1);
      }
    }, 1000);
  }

  private stopTakeoverTimer() {
    if (this.takeoverTimerId) {
      clearInterval(this.takeoverTimerId);
      this.takeoverTimerId = null;
    }
  }

  private updateVncVisualViewport = () => {
    if (typeof window === 'undefined') return;
    const viewport = window.visualViewport;
    if (!viewport) return;
    this.vncViewportHeight.set(Math.round(viewport.height));
    this.vncKeyboardOpen.set(window.innerHeight - viewport.height > 120);
  };

  private attachVncVisualViewport() {
    if (typeof window === 'undefined' || !window.visualViewport) return;
    this.vncVisualViewport = window.visualViewport;
    this.vncVisualViewport.addEventListener('resize', this.updateVncVisualViewport);
    this.vncVisualViewport.addEventListener('scroll', this.updateVncVisualViewport);
    this.updateVncVisualViewport();
  }

  private detachVncVisualViewport() {
    if (this.vncVisualViewport) {
      this.vncVisualViewport.removeEventListener('resize', this.updateVncVisualViewport);
      this.vncVisualViewport.removeEventListener('scroll', this.updateVncVisualViewport);
      this.vncVisualViewport = undefined;
    }
    this.vncViewportHeight.set(null);
    this.vncKeyboardOpen.set(false);
  }

  openTakeoverModal() {
    if (typeof document !== 'undefined' && document.activeElement instanceof HTMLElement) {
      this.vncPreviouslyFocused = document.activeElement;
    }
    this.chooseDefaultVncMode();
    this.vncConnection.set('idle');
    this.vncError.set(null);
    this.vncClaimError.set(null);
    this.vncRetryCount.set(0);
    this.vncModalOpen.set(true);
    this.attachVncVisualViewport();
    // Opening the viewer only verifies the cached lease. An inactive, expired,
    // or unknown lease always requires an explicit user claim/retry action.
    this.refreshTakeoverStatus();
  }

  closeTakeoverModal() {
    this.takeoverEpoch += 1;
    this.stopTakeoverTimer();
    this.stopTakeoverRenewal();
    this.disconnectRfb();
    this.detachVncVisualViewport();
    this.vncTarget = undefined;
    this.vncModeManuallySelected.set(false);
    this.vncModalOpen.set(false);
    this.activeTakeoverJobId.set(null);
    const previous = this.vncPreviouslyFocused;
    this.vncPreviouslyFocused = undefined;
    queueMicrotask(() => previous?.focus({ preventScroll: true }));
  }

  retryTakeoverClaim() {
    if (this.takeoverStatus()?.is_takeover_active || this.isClaimingTakeover()) return;
    this.vncClaimError.set(null);
    this.claimTakeover();
  }

  claimTakeover() {
    const epoch = ++this.takeoverEpoch;
    this.vncClaimError.set(null);
    this.isClaimingTakeover.set(true);
    this.api.claimTakeover('operator', 300).subscribe({
      next: (res) => {
        if (epoch !== this.takeoverEpoch) return;
        this.takeoverInputRevoked = false;
        this.takeoverStatusUnknown.set(false);
        this.takeoverStatusError.set(null);
        this.showToast('Exclusive operator takeover claimed! Automation paused.', 'warning');
        this.isClaimingTakeover.set(false);
        this.takeoverCountdown.set(res.lease_seconds || 300);
        this.refreshTakeoverStatus();
      },
      error: (err) => {
        if (epoch !== this.takeoverEpoch) return;
        const message = classifyHttpError(err).message || 'Failed to claim takeover lease';
        this.markTakeoverInactive();
        this.vncClaimError.set(`${message}. Tap Try again / Claim control when ready.`);
        this.showToast(message, 'error');
        this.isClaimingTakeover.set(false);
      },
    });
  }

  retryTakeoverStatus() {
    this.takeoverStatusError.set(null);
    this.refreshTakeoverStatus();
  }

  releaseTakeover() {
    if (!this.takeoverOwnerActionEnabled()) return;
    const epoch = ++this.takeoverEpoch;
    this.isReleasingTakeover.set(true);
    this.markTakeoverInactive();
    this.api.releaseTakeover('operator', false).subscribe({
      next: () => {
        if (epoch !== this.takeoverEpoch) return;
        this.showToast(
          'Takeover lease released. Automation remains paused awaiting safe resume revalidation.',
          'info',
        );
        this.isReleasingTakeover.set(false);
        this.stopTakeoverTimer();
        this.refreshTakeoverStatus();
      },
      error: (err) => {
        if (epoch !== this.takeoverEpoch) return;
        this.showToast(classifyHttpError(err).message || 'Failed to release takeover', 'error');
        this.isReleasingTakeover.set(false);
      },
    });
  }

  reopenAuthSession() {
    if (!this.takeoverOwnerActionEnabled()) return;
    this.isReopeningAuth.set(true);
    const jobId =
      this.activeTakeoverJobId() ||
      (this.automationStatus()?.active_job as { id?: string } | undefined)?.id;
    this.api.reopenAuthSession(jobId).subscribe({
      next: (res) => {
        this.showToast(
          res.message || 'Fresh browser session requested. Waiting for authentication challenge.',
          'info',
        );
        this.isReopeningAuth.set(false);
        this.closeTakeoverModal();
        this.refreshTakeoverStatus();
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(
          classifyHttpError(err).message || 'Unable to reopen authentication session',
          'error',
        );
        this.isReopeningAuth.set(false);
      },
    });
  }

  resumeFromTakeover() {
    if (!this.takeoverOwnerActionEnabled()) return;
    this.isResumingTakeover.set(true);
    const jobId =
      this.activeTakeoverJobId() ||
      (this.automationStatus()?.active_job as { id?: string } | undefined)?.id;
    this.api.resumeTakeover(jobId).subscribe({
      next: (res) => {
        this.showToast(
          res.message || 'Safe resume revalidation succeeded! Automation unpaused.',
          'success',
        );
        this.isResumingTakeover.set(false);
        this.closeTakeoverModal();
        this.refreshTakeoverStatus();
        this.refreshPoll();
      },
      error: (err) => {
        this.showToast(
          classifyHttpError(err).message || 'Safe resume rejected: revalidation checks failed',
          'error',
        );
        this.isResumingTakeover.set(false);
      },
    });
  }

  getPlatformBadgeClass(platform: string): string {
    const p = (platform || '').toLowerCase();
    if (p.includes('greenhouse'))
      return 'bg-emerald-950 text-emerald-300 border border-emerald-800';
    if (p.includes('lever')) return 'bg-purple-950 text-purple-300 border border-purple-800';
    if (p.includes('workday')) return 'bg-blue-950 text-blue-300 border border-blue-800';
    if (p.includes('indeed')) return 'bg-indigo-950 text-indigo-300 border border-indigo-800';
    if (p.includes('linkedin')) return 'bg-sky-950 text-sky-300 border border-sky-800';
    return 'bg-slate-800 text-slate-300 border border-slate-700';
  }
}
