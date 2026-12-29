import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter, Router } from '@angular/router';
import { HttpErrorResponse } from '@angular/common/http';
import { of, Subject, throwError } from 'rxjs';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from './app';
import { routes } from './app.routes';
import { ConsoleComponent } from './features/console/console.component';
import { MetricsComponent } from './features/metrics/metrics.component';
import { OverviewComponent } from './features/overview/overview.component';
import { ProfileComponent } from './features/profile/profile.component';
import { ScrapingComponent } from './features/scraping/scraping.component';
import { classifyHttpError, type LogEntry } from './models/types';
import { ApiService } from './services/api.service';
import {
  AuthSessionService,
  isSafeRelativeRedirect,
  sanitizeRelativeRedirect,
} from './services/auth-session.service';
import { DashboardStateService } from './services/dashboard-state.service';
import { NotificationService } from './services/notification.service';
import { TakeoverVncService } from './services/takeover-vnc.service';
import {
  VncClientService,
  type RfbConnectionEvent,
  type RfbLike,
} from './services/vnc-client.service';

function makeApiMock() {
  return {
    resolveUrl: vi.fn((p: string) => p),
    getExportUrl: vi.fn(() => '/api/export'),
    getTrackerExportCsvUrl: vi.fn(() => '/api/tracker/export'),
    getStats: vi.fn(() =>
      of({
        pending: 2,
        applied_folders: 1,
        tracker: {
          total_records: 900,
          applied: 300,
          auto_filled: 0,
          skipped: 100,
          failed: 90,
          platforms: { linkedin: 600, greenhouse: 300 } as Record<string, number>,
        },
        db: {
          total_records: 900,
          applied: 300,
          auto_filled: 0,
          pending: 410,
          failed: 90,
          skipped: 100,
          platforms: { linkedin: 600, greenhouse: 300 } as Record<string, number>,
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 1 },
      }),
    ),
    getApplications: vi.fn(() =>
      of({
        items: [
          {
            id: 'app_1',
            company: 'Acme',
            title: 'Staff Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            cv_filename: 'CV_Acme.pdf',
            has_cover_letter: true,
            cover_letter_preview: 'Hello',
            pdf_url: '/files/applications/app_1/CV_Acme.pdf',
            created_at: '2026-01-01T10:00:00Z',
            platform: 'greenhouse',
            status: 'pending',
            job_id: 'job_1',
            job_state: 'unknown_question',
          },
        ],
        total: 1,
        version: 'v1',
        counts: {
          all: 1,
          queued: 0,
          action_required: 1,
          pending: 1,
          applied: 0,
          skipped: 0,
          failed: 0,
        },
      }),
    ),
    getApplication: vi.fn(() =>
      of({
        id: 'app_1',
        company: 'Acme',
        title: 'Staff Rust Engineer',
        job_url: 'https://boards.greenhouse.io/acme/jobs/1',
        cv_filename: 'CV_Acme.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_Acme.pdf',
        cover_letter: 'Private cover letter text',
        tailored_resume: {},
        bookmarklet: 'javascript:void(0)',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      }),
    ),
    getApplicationAutomationStatus: vi.fn(() => of({ app_id: 'app_1', jobs: [] })),
    getApplicationAutomationEvents: vi.fn(() =>
      of({ app_id: 'app_1', events: [], next_after: 0, has_more: false }),
    ),
    getTracker: vi.fn((_status?: string, _limit?: number, _offset?: number) =>
      of({
        records: [
          {
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'Staff Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            platform: 'greenhouse',
            status: 'applied',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 900,
        version: 't1',
      }),
    ),
    getPipelineStatus: vi.fn(() =>
      of({
        is_running: false,
        status: 'idle',
        started_at: '',
        logs: [
          { time: '12:00:01', level: 'INFO', category: 'Pipeline', message: 'Started run' },
          { time: '12:00:02', level: 'WARN', category: 'Scraper', message: 'Rate limit hint' },
          {
            time: '12:00:03',
            level: 'ERROR',
            category: 'Auth',
            message: 'Cookie expired on board',
          },
        ] as LogEntry[],
      }),
    ),
    getAutomationStatus: vi.fn(() =>
      of({
        is_active: false,
        is_paused: false,
        is_stopped: false,
        browser_active: false,
      }),
    ),
    getAutomationFunnel: vi.fn(() =>
      of({
        verified_autonomous_submissions: 0,
        jobs_tracked: 2,
        runnable_jobs: 1,
        jobs_queued: 2,
        jobs_with_attempt: 1,
        current_auth_blocked_jobs: 0,
        current_site_changed_jobs: 0,
        historical_auth_blocked_attempts: 0,
        historical_site_changed_attempts: 0,
        total_attempts: 1,
        current_permanent_failures: 0,
        current_retry_wait_jobs: 0,
        current_skipped_jobs: 0,
        generated_artifacts: 3,
        manual_applied: 1,
        applied_artifacts: 1,
        unqueued_artifacts: 1,
        jobs_attempted: 1,
        auth_required: 0,
        site_changed: 0,
        permanent_failures: 0,
        retries: 0,
        unknown: 0,
        jobs_total: 2,
        attempts_total: 1,
        deprecated_fields: [],
        job_states: {},
        attempt_outcomes: {},
      }),
    ),
    getAuthStatus: vi.fn(() =>
      of({
        profile_dir: '/tmp/profile',
        platforms: {
          linkedin: {
            configured: true,
            login_url: 'https://www.linkedin.com/login',
            status: 'logged_in',
          },
          bestjobs: {
            configured: false,
            login_url: 'https://www.bestjobs.eu/login',
            status: 'not_logged_in',
          },
          ejobs: {
            configured: false,
            login_url: 'https://www.ejobs.ro/login',
            status: 'not_logged_in',
          },
          google: {
            configured: false,
            login_url: 'https://accounts.google.com',
            status: 'not_logged_in',
          },
        },
      }),
    ),
    getAuthSession: vi.fn(() =>
      of({
        authenticated: true,
        mode: 'local' as 'local' | 'cloudflare_access',
        identity: 'local-operator' as string | null,
        expires_at: null as number | null,
        expires_in: null as number | null,
        sign_out_url: null as string | null,
        reauth_url: '/',
      }),
    ),
    logoutDashboardSession: vi.fn(() =>
      of({
        status: 'signed_out',
        mode: 'local' as 'local' | 'cloudflare_access',
        redirect_url: '/',
        cleared_cookies: ['CF_Authorization'],
      }),
    ),
    logoutPlatform: vi.fn((platform: string) =>
      of({
        status: 'logged_out',
        platform,
        cleared_cookies: 2,
        message: `Cleared 2 stored session cookies for ${platform}.`,
        profile_dir: '/tmp/profile',
        platforms: {
          linkedin: {
            configured: false,
            login_url: 'https://www.linkedin.com/login',
            status: 'not_logged_in',
          },
          bestjobs: {
            configured: false,
            login_url: 'https://www.bestjobs.eu/login',
            status: 'not_logged_in',
          },
          ejobs: {
            configured: false,
            login_url: 'https://www.ejobs.ro/login',
            status: 'not_logged_in',
          },
          google: {
            configured: false,
            login_url: 'https://accounts.google.com',
            status: 'not_logged_in',
          },
        },
      }),
    ),
    launchAuthLogin: vi.fn(() =>
      throwError(
        () => new HttpErrorResponse({ status: 503, error: { detail: 'protected runtime' } }),
      ),
    ),
    syncDesktopChrome: vi.fn(() => of({ status: 'ok', message: 'Synced cookies' })),
    getProfile: vi.fn(() =>
      of({
        full_name: 'Ada Lovelace',
        first_name: 'Ada',
        last_name: 'Lovelace',
        email: 'ada@example.test',
        phone: '+40-700-000-000',
        city: 'London',
        country: 'UK',
        address: '',
        postal_code: '',
        linkedin_url: 'https://www.linkedin.com/in/ada',
        github_url: 'https://github.com/ada',
        portfolio_url: '',
        languages: 'English',
        current_company: 'Analytical Engines',
        current_title: 'Principal Engineer',
        years_of_experience: '8',
        education_institution: '',
        education_degree: '',
        work_authorization: 'EU',
        sponsorship_required: 'No',
        notice_period: '30 days',
        salary_expectation: '120000 EUR',
        willing_to_relocate: 'No',
        remote_preference: 'Remote',
        gender: '',
        veteran_status: '',
        disability_status: '',
      }),
    ),
    updateProfile: vi.fn(() => of({ status: 'saved' })),
    getPublicCvPreview: vi.fn(() =>
      of({
        status: 'ready',
        preview: {
          name: 'Ada Lovelace',
          location: 'London, UK',
          links: [{ label: 'GitHub', url: 'https://github.com/ada' }],
          section_titles: ['Professional summary', 'Skills'],
          section_count: 2,
          html: '<html><body>Ada Lovelace</body></html>',
          stripped_pii_fields: ['email', 'phone'],
        },
        error: null,
      }),
    ),
    runPipeline: vi.fn(() =>
      of({ status: 'started', message: 'Pipeline started', unused_settings: [] }),
    ),
    clearLogs: vi.fn(() => of({ status: 'cleared' })),
    deleteApplication: vi.fn(() => of({ status: 'deleted' })),
    clearFailed: vi.fn(() => of({ status: 'ok', message: 'Cleared', removed_count: 0 })),
    stopAutomation: vi.fn(() => of({ status: 'stopped', message: 'Stopped' })),
    clearAutomationState: vi.fn(() =>
      of({
        status: 'cleared',
        message: 'Reset',
        reset_jobs_count: 0,
        browser_closed: true,
        is_paused: false,
        is_stopped: false,
      }),
    ),
    pruneDuplicates: vi.fn(() => of({ status: 'ok', message: 'Pruned', pruned_count: 0 })),
    pruneInactive: vi.fn(() => of({ status: 'ok', message: 'Pruned', pruned_count: 0 })),
    skipJob: vi.fn(() => of({ status: 'ok', message: 'Skipped', skipped: true })),
    cancelJob: vi.fn(() => of({ status: 'ok', message: 'Cancelled', cancelled: true })),
    resolveJob: vi.fn(() => of({ status: 'ok', message: 'Resolved', resolved: true })),
    requeue: vi.fn(() => of({ status: 'not_found', requeued: false, count: 0 })),
    batchRequeue: vi.fn(() => of({ status: 'ok', count: 1 })),
    importBackup: vi.fn(() => of({ imported_applications: 2, merged_db_records: 3 })),
    getNotifications: vi.fn(() =>
      of({ status: 'success', notifications: [], unread_count: 0, total: 0, latest_id: 0 }),
    ),
    getVncCredentials: vi.fn(() => of({ password: 'secret' })),
    getTakeoverStatus: vi.fn(() =>
      of({
        status: 'inactive',
        is_takeover_active: false,
        owner: null,
        expires_at: null,
        is_current_owner: false,
        is_paused: true,
        is_stopped: false,
        read_only: true,
      }),
    ),
    claimTakeover: vi.fn(() =>
      of({
        status: 'active',
        owner: 'operator',
        expires_at: new Date(Date.now() + 300_000).toISOString(),
        lease_seconds: 300,
      }),
    ),
    releaseTakeover: vi.fn(() => of({ status: 'success', message: 'Released' })),
    renewTakeover: vi.fn(() =>
      of({
        status: 'active',
        owner: 'operator',
        expires_at: new Date(Date.now() + 300_000).toISOString(),
        lease_seconds: 300,
      }),
    ),
    resumeTakeover: vi.fn(() => of({ status: 'success', action: 'resumed', message: 'Resumed' })),
    reopenAuthSession: vi.fn(() =>
      throwError(
        () => new HttpErrorResponse({ status: 503, error: { detail: 'protected runtime' } }),
      ),
    ),
  };
}

class FakeRfb implements RfbLike {
  viewOnly = true;
  clipViewport = false;
  dragViewport = false;
  scaleViewport = true;
  resizeSession = false;
  focusOnClick = true;
  disconnected = false;
  sentKeys: { keysym: number; code: string | null }[] = [];
  pasted: string[] = [];
  listeners = new Map<string, (e: RfbConnectionEvent) => void>();

  addEventListener(type: string, listener: (event: RfbConnectionEvent) => void): void {
    this.listeners.set(type, listener);
  }
  removeEventListener(type: string): void {
    this.listeners.delete(type);
  }
  disconnect(): void {
    this.disconnected = true;
  }
  focus(): void {}
  sendKey(keysym: number, code: string | null): void {
    this.sentKeys.push({ keysym, code });
  }
  clipboardPasteFrom(text: string): void {
    this.pasted.push(text);
  }
  emit(type: string, detail?: unknown): void {
    const fn = this.listeners.get(type);
    if (fn) fn(new CustomEvent(type, { detail }) as RfbConnectionEvent);
  }
}

describe('Error Classification - classifyHttpError', () => {
  it('classifies network, auth, 404, and server errors safely without leaking HTML', () => {
    expect(classifyHttpError({ status: 0 }).category).toBe('network');
    expect(classifyHttpError({ status: 401 }).category).toBe('auth');
    expect(classifyHttpError({ status: 404 }).category).toBe('routing');
    expect(classifyHttpError({ status: 502 }).category).toBe('server');
    const htmlErr = classifyHttpError({
      status: 500,
      error: { detail: '<!DOCTYPE html><b>boom</b>' },
    });
    expect(htmlErr.message).not.toContain('DOCTYPE');
  });
});

describe('AuthSessionService & Safe Relative Redirects', () => {
  it('rejects external, protocol-relative, backslash, and tab-injected redirects', () => {
    expect(isSafeRelativeRedirect('/')).toBe(true);
    expect(isSafeRelativeRedirect('/accounts')).toBe(true);
    expect(isSafeRelativeRedirect('/cdn-cgi/access/logout')).toBe(true);
    expect(isSafeRelativeRedirect('//evil.example.com')).toBe(false);
    expect(isSafeRelativeRedirect('/\t/evil.example.com')).toBe(false);
    expect(isSafeRelativeRedirect('/\n/evil.example.com')).toBe(false);
    expect(isSafeRelativeRedirect('https://evil.example.com/phish')).toBe(false);
    expect(isSafeRelativeRedirect('/\\evil.example.com')).toBe(false);
    expect(sanitizeRelativeRedirect('https://evil.example.com', '/overview')).toBe('/overview');
  });

  it('halts polling on 401, handles status 0 probe in CF mode, and syncs remote sign-out', () => {
    const api = makeApiMock();
    TestBed.configureTestingModule({
      providers: [{ provide: ApiService, useValue: api }],
    });
    const auth = TestBed.inject(AuthSessionService);
    const blockedSpy = vi.fn();
    auth.onSessionBlocked(blockedSpy);

    auth.handleHttpAuthError(
      new HttpErrorResponse({ status: 401, error: { detail: 'Missing JWT' } }),
    );
    expect(auth.sessionState()).toBe('expired');
    expect(auth.isSessionBlocked()).toBe(true);
    expect(auth.identityLabel()).toBe('Signed out');
    expect(blockedSpy).toHaveBeenCalledTimes(1);

    // Restore as cloudflare_access, then simulate status 0 CORS redirect
    api.getAuthSession.mockReturnValueOnce(
      of({
        authenticated: true,
        mode: 'cloudflare_access',
        identity: 'op@example.test',
        expires_at: 9_999_999_999,
        expires_in: 300,
        sign_out_url: '/cdn-cgi/access/logout',
        reauth_url: '/',
      }),
    );
    auth.refreshSession(true);
    expect(auth.sessionState()).toBe('active');

    api.getAuthSession.mockReturnValueOnce(throwError(() => new HttpErrorResponse({ status: 0 })));
    auth.handleHttpAuthError(new HttpErrorResponse({ status: 0 }), '/api/stats');
    expect(auth.sessionState()).toBe('expired');
    expect(auth.isSessionBlocked()).toBe(true);

    // Multi-tab storage event sign-out
    auth.sessionState.set('active');
    window.dispatchEvent(
      new StorageEvent('storage', {
        key: 'job_applier_auth_sync_event',
        newValue: JSON.stringify({ type: 'signed_out', ts: Date.now() }),
      }),
    );
    expect(auth.sessionState()).toBe('signed_out');
    expect(auth.isSessionBlocked()).toBe(true);
  });
});

describe('TakeoverVncService', () => {
  afterEach(() => vi.useRealTimers());

  it('enforces read-only, enables input after claim, resets in-flight claim on deactivate, and bounds reconnects', async () => {
    vi.useFakeTimers();
    const api = makeApiMock();
    const fakeRfb = new FakeRfb();
    const vncClientMock = {
      create: vi.fn(() => fakeRfb),
      createAsync: vi.fn(async () => fakeRfb),
    };

    TestBed.configureTestingModule({
      providers: [
        { provide: ApiService, useValue: api },
        { provide: VncClientService, useValue: vncClientMock },
      ],
    });
    const svc = TestBed.inject(TakeoverVncService);
    const toasts: string[] = [];
    svc.configureCallbacks((m) => toasts.push(m));

    const div = document.createElement('div');
    svc.attachTarget({ nativeElement: div });
    svc.activate('job_42', true);
    await Promise.resolve();
    await Promise.resolve();
    fakeRfb.emit('connect');

    expect(svc.vncConnection()).toBe('connected');
    expect(svc.vncInputEnabled()).toBe(false);
    expect(fakeRfb.viewOnly).toBe(true);

    // Unclean disconnects retry exactly 3 times (1s, 2s, 5s) then stop at error.
    fakeRfb.emit('disconnect', { clean: false });
    expect(svc.vncRetryCount()).toBe(1);
    vi.advanceTimersByTime(1000);
    await Promise.resolve();
    fakeRfb.emit('disconnect', { clean: false });
    expect(svc.vncRetryCount()).toBe(2);
    vi.advanceTimersByTime(2000);
    await Promise.resolve();
    fakeRfb.emit('disconnect', { clean: false });
    expect(svc.vncRetryCount()).toBe(3);
    vi.advanceTimersByTime(5000);
    await Promise.resolve();
    fakeRfb.emit('disconnect', { clean: false });
    expect(svc.vncConnection()).toBe('error');

    // In-flight claim must reset cleanly when leaving Live View
    const pendingClaim = new Subject<{
      status: string;
      owner: string;
      expires_at: string;
      lease_seconds: number;
    }>();
    api.claimTakeover.mockReturnValueOnce(pendingClaim.asObservable());
    svc.claimTakeover();
    expect(svc.isClaimingTakeover()).toBe(true);
    svc.deactivate();
    expect(svc.isClaimingTakeover()).toBe(false);
    expect(svc.activeTakeoverJobId()).toBeNull();
    pendingClaim.next({
      status: 'active',
      owner: 'operator',
      expires_at: new Date(Date.now() + 300_000).toISOString(),
      lease_seconds: 300,
    });
    expect(svc.takeoverStatus()?.is_takeover_active).toBe(false);

    // Unicode safety & 503 reopen-auth guidance
    svc.activate(undefined, false);
    api.claimTakeover.mockReturnValueOnce(
      of({
        status: 'active',
        owner: 'operator',
        expires_at: new Date(Date.now() + 300_000).toISOString(),
        lease_seconds: 300,
      }),
    );
    svc.reopenAuthSession();
    expect(svc.reopenAuthNotice()).toContain('protected runtime');
    svc.deactivate();
  });
});

describe('Modular App Shell & Feature Views', () => {
  let api: ReturnType<typeof makeApiMock>;
  let streamConnectedSig = signal(true);

  beforeEach(() => {
    api = makeApiMock();
    streamConnectedSig = signal(true);
    vi.spyOn(window, 'confirm').mockReturnValue(true);
    TestBed.configureTestingModule({
      imports: [App],
      providers: [
        provideRouter(routes),
        { provide: ApiService, useValue: api },
        {
          provide: NotificationService,
          useValue: {
            notifications: signal([]),
            unreadCount: signal(0),
            streamConnected: streamConnectedSig,
            isPaused: signal(false),
            isStopped: signal(false),
            activeJob: signal<Record<string, unknown> | null>(null),
            sessionExpired: signal(false),
            permissionState: signal('default'),
            nativeEnabled: signal(false),
            soundEnabled: signal(false),
            connectEventStream: vi.fn(),
            disconnectEventStream: vi.fn(),
            ackAll: vi.fn(),
            clearAll: vi.fn(),
            ackNotification: vi.fn(),
            dismissNotification: vi.fn(),
            setNativeNotificationsEnabled: vi.fn(),
            setSoundEnabled: vi.fn(),
            playNotificationSound: vi.fn(),
          },
        },
      ],
    });
  });

  afterEach(() => {
    TestBed.inject(DashboardStateService).destroy();
    vi.restoreAllMocks();
  });

  it('advances retry backoff from 5s to 15s and skips polling degraded resources', () => {
    const state = TestBed.inject(DashboardStateService);
    api.getStats.mockReturnValue(throwError(() => ({ status: 503 })));
    state.fetchStats().subscribe();

    expect(state.retryAttempt()).toBe(1);
    expect(state.retryCountdown()).toBe(5);

    vi.mocked(api.getStats).mockClear();
    state.refreshPoll();
    expect(api.getStats).not.toHaveBeenCalled();

    state.retryFailedResources();
    expect(state.retryAttempt()).toBe(2);
    expect(state.retryCountdown()).toBe(15);

    api.getStats.mockReturnValue(
      of({
        pending: 0,
        applied_folders: 0,
        tracker: {
          total_records: 0,
          applied: 0,
          auto_filled: 0,
          skipped: 0,
          failed: 0,
          platforms: {},
        },
        db: {
          total_records: 0,
          applied: 0,
          auto_filled: 0,
          pending: 0,
          failed: 0,
          skipped: 0,
          platforms: {},
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 0 },
      }),
    );
    state.retryFailedResources();
    expect(state.retryAttempt()).toBe(1);
    expect(state.hasDegradedResources()).toBe(false);
  });

  it('reports adaptive polling interval for active, SSE idle, and fallback idle', () => {
    const state = TestBed.inject(DashboardStateService);
    streamConnectedSig.set(true);
    expect(state.pollIntervalMs()).toBe(15000);
    streamConnectedSig.set(false);
    expect(state.pollIntervalMs()).toBe(5000);
    state.pipelineStatus.set({ is_running: true, status: 'running', started_at: '', logs: [] });
    expect(state.pollIntervalMs()).toBe(2000);
  });

  it('treats requeue count 0 as an error toast instead of false success', () => {
    const state = TestBed.inject(DashboardStateService);
    state.requeueApp({ job_url: 'https://example.test/job/1' });
    expect(state.toast().type).toBe('error');
  });

  it('requires confirmation before destructive actions including prune duplicates and inactive', () => {
    const state = TestBed.inject(DashboardStateService);
    const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(false);

    state.deleteApp('app_1');
    state.clearFailed();
    state.stopAutomation();
    state.clearAutomationState();
    state.skipJob('job_1');
    state.cancelJob('job_1');
    state.pruneDuplicates();
    state.pruneInactive();

    expect(confirmSpy).toHaveBeenCalledTimes(8);
    expect(api.deleteApplication).not.toHaveBeenCalled();
    expect(api.clearFailed).not.toHaveBeenCalled();
    expect(api.stopAutomation).not.toHaveBeenCalled();
    expect(api.clearAutomationState).not.toHaveBeenCalled();
    expect(api.skipJob).not.toHaveBeenCalled();
    expect(api.cancelJob).not.toHaveBeenCalled();
    expect(api.pruneDuplicates).not.toHaveBeenCalled();
    expect(api.pruneInactive).not.toHaveBeenCalled();
  });

  it('shows error toast and keeps resolve modal open on HTTP 200 false responses', () => {
    const state = TestBed.inject(DashboardStateService);
    api.resolveJob.mockReturnValueOnce(of({ status: 'ok', message: '', resolved: false }));
    state.openResolveModal('job_1', 'work_auth');
    state.resolveAnswerText.set('Yes');
    state.submitResolveQuestion();
    expect(state.toast().type).toBe('error');
    expect(state.resolveModalOpen()).toBe(true);

    api.skipJob.mockReturnValueOnce(of({ status: 'ok', message: '', skipped: false }));
    state.skipJob('job_1');
    expect(state.toast().type).toBe('error');

    api.cancelJob.mockReturnValueOnce(of({ status: 'ok', message: '', cancelled: false }));
    state.cancelJob('job_1');
    expect(state.toast().type).toBe('error');
  });

  it('clears private modal data immediately on sign-out', () => {
    const state = TestBed.inject(DashboardStateService);
    const auth = TestBed.inject(AuthSessionService);
    state.init();
    state.openReviewModal('app_1');
    expect(state.selectedApp()?.cover_letter).toBe('Private cover letter text');

    auth.signOut();
    expect(state.selectedApp()).toBeNull();
    expect(state.applications()).toEqual([]);
    expect(state.profile()).toBeNull();
    expect(auth.identityLabel()).toBe('Signed out');
  });

  it('uses tracker non-dismissed + disk-only totals for All time and sends exact rows for filtered Queue All', () => {
    const state = TestBed.inject(DashboardStateService);
    // Simulate db.total_records including 50 dismissed rows (950), tracker having 900 non-dismissed + 2 disk-only (902).
    api.getStats.mockReturnValue(
      of({
        pending: 2,
        applied_folders: 302,
        tracker: {
          total_records: 900,
          applied: 300,
          auto_filled: 0,
          skipped: 100,
          failed: 90,
          platforms: { linkedin: 600, greenhouse: 300 } as Record<string, number>,
        },
        db: {
          total_records: 950,
          applied: 300,
          auto_filled: 0,
          pending: 410,
          failed: 90,
          skipped: 100,
          platforms: { linkedin: 650, greenhouse: 300 } as Record<string, number>,
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 1 },
      }),
    );
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'Staff Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            platform: 'greenhouse',
            status: 'applied',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 902,
        version: 't1',
      }),
    );
    state.init();
    const fixture = TestBed.createComponent(MetricsComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    // All-time total must match trackerTotal (902 = non-dismissed + disk-only), NOT db.total_records (950).
    expect(comp.rangeStats().total).toBe(902);
    expect(comp.rangeStats().applied).toBe(300);
    expect(comp.rangeStats().failed).toBe(90);

    // Selecting a table status filter (e.g. Applied) must NOT drop disk-only records (902 -> 900).
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'Staff Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            platform: 'greenhouse',
            status: 'applied',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 302,
        version: 't1',
      }),
    );
    state.trackerFilter.set('applied');
    state.loadTracker();
    fixture.detectChanges();
    expect(state.trackerTotal()).toBe(302);
    expect(comp.rangeStats().total).toBe(902);

    api.getTracker.mockReturnValue(of({ records: [], total: 90, version: 't1' }));
    state.trackerFilter.set('failed');
    state.loadTracker();
    fixture.detectChanges();
    expect(state.trackerTotal()).toBe(90);
    expect(comp.rangeStats().total).toBe(902);

    // Restore unfiltered rows before testing 24h Queue All exact visible rows.
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'Staff Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            platform: 'greenhouse',
            status: 'applied',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 902,
        version: 't1',
      }),
    );
    state.trackerFilter.set('');
    state.loadTracker();
    fixture.detectChanges();
    expect(comp.rangeStats().total).toBe(902);

    // 24h Queue All must send exact visible rows, NOT requeue_all: true!
    comp.timeRange.set('24h');
    fixture.detectChanges();
    state.sendAllTrackerToQueue(comp.visibleRecords(), comp.rangeLabel());
    expect(api.batchRequeue).toHaveBeenCalledWith({
      items: [expect.objectContaining({ job_url: 'https://boards.greenhouse.io/acme/jobs/1' })],
    });
  });

  it('preserves Total Tracked when status filter changes while initial unfiltered tracker request is pending', () => {
    const state = TestBed.inject(DashboardStateService);
    api.getStats.mockReturnValue(
      of({
        pending: 2,
        applied_folders: 302,
        tracker: {
          total_records: 900,
          applied: 300,
          auto_filled: 0,
          skipped: 100,
          failed: 90,
          platforms: { linkedin: 600, greenhouse: 300 } as Record<string, number>,
        },
        db: {
          total_records: 950,
          applied: 300,
          auto_filled: 0,
          pending: 410,
          failed: 90,
          skipped: 100,
          platforms: { linkedin: 650, greenhouse: 300 } as Record<string, number>,
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 1 },
      }),
    );

    type TrackerPage = {
      records: Array<{
        timestamp: string;
        company: string;
        title: string;
        job_url: string;
        platform: string;
        status: string;
        submission_type: string;
        folder_name: string;
      }>;
      total: number;
      version: string;
    };
    const initialUnfiltered$ = new Subject<TrackerPage>();
    const filteredFailed$ = new Subject<TrackerPage>();
    api.getTracker.mockImplementation((status?: string) => {
      if (!status) return initialUnfiltered$.asObservable();
      return filteredFailed$.asObservable();
    });

    state.init();
    const fixture = TestBed.createComponent(MetricsComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    // User switches filter to Failed before initial unfiltered tracker response arrives.
    state.trackerFilter.set('failed');
    state.loadTracker();
    fixture.detectChanges();

    // Filtered response arrives first, then the earlier unfiltered response completes.
    filteredFailed$.next({
      records: [
        {
          timestamp: new Date().toISOString(),
          company: 'Beta',
          title: 'Failed Role',
          job_url: 'https://boards.greenhouse.io/beta/jobs/2',
          platform: 'greenhouse',
          status: 'failed',
          submission_type: 'autonomous_browser',
          folder_name: 'app_2',
        },
      ],
      total: 90,
      version: 't1',
    });
    filteredFailed$.complete();
    fixture.detectChanges();

    initialUnfiltered$.next({
      records: [
        {
          timestamp: new Date().toISOString(),
          company: 'Acme',
          title: 'Staff Rust Engineer',
          job_url: 'https://boards.greenhouse.io/acme/jobs/1',
          platform: 'greenhouse',
          status: 'applied',
          submission_type: 'manual',
          folder_name: 'app_1',
        },
      ],
      total: 902,
      version: 't1',
    });
    initialUnfiltered$.complete();
    fixture.detectChanges();

    // Table state stays on the active Failed filter while Total Tracked preserves disk-only records (902).
    expect(state.trackerTotal()).toBe(90);
    expect(state.trackerRecords().map((r) => r.status)).toEqual(['failed']);
    expect(comp.rangeStats().total).toBe(902);

    // Reverse arrival order after clearing cached total (e.g. post-import refresh while filtered):
    // unfiltered total finishes while a filtered request is still pending.
    state.trackerUnfilteredTotal.set(null);
    const backgroundUnfiltered$ = new Subject<TrackerPage>();
    const secondFiltered$ = new Subject<TrackerPage>();
    api.getTracker.mockImplementation((status?: string) => {
      if (!status) return backgroundUnfiltered$.asObservable();
      return secondFiltered$.asObservable();
    });

    state.loadTracker();
    backgroundUnfiltered$.next({ records: [], total: 905, version: 't2' });
    backgroundUnfiltered$.complete();
    secondFiltered$.next({ records: [], total: 88, version: 't2' });
    secondFiltered$.complete();
    fixture.detectChanges();

    expect(state.trackerTotal()).toBe(88);
    expect(comp.rangeStats().total).toBe(905);
  });

  it('renders Resolve, Skip, and error state in OverviewComponent', () => {
    const state = TestBed.inject(DashboardStateService);
    state.init();
    const fixture = TestBed.createComponent(OverviewComponent);
    fixture.detectChanges();

    const text = fixture.nativeElement.textContent as string;
    expect(text).toContain('Resolve');
    expect(text).toContain('Skip');

    state.applications.set([]);
    state.setResourceStatus('applications', 'error', classifyHttpError({ status: 500 }));
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Unable to load applications');
    expect(fixture.nativeElement.textContent).not.toContain('No applications in this view');
  });

  it('tracks console pausedDelta accurately across 300-line eviction and uses stable row keys', () => {
    const state = TestBed.inject(DashboardStateService);
    const baseLogs: LogEntry[] = Array.from({ length: 300 }, (_, i) => ({
      time: `12:00:${String(i).padStart(3, '0')}`,
      level: 'INFO',
      category: 'Pipeline',
      message: `line-${i}`,
    }));
    state.pipelineStatus.set({
      is_running: true,
      status: 'running',
      started_at: '',
      logs: baseLogs,
    });

    const fixture = TestBed.createComponent(ConsoleComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    comp.togglePauseStream();
    const shiftedLogs: LogEntry[] = [
      ...baseLogs.slice(40),
      ...Array.from({ length: 40 }, (_, i) => ({
        time: `12:05:${String(i).padStart(3, '0')}`,
        level: 'INFO' as const,
        category: 'Pipeline',
        message: `new-${i}`,
      })),
    ];
    state.pipelineStatus.set({
      is_running: true,
      status: 'running',
      started_at: '',
      logs: shiftedLogs,
    });
    expect(comp.pausedDelta()).toBe(40);
  });

  it('preserves unsaved profile edits across navigation and mid-save edits', () => {
    const state = TestBed.inject(DashboardStateService);
    const save$ = new Subject<{ status: string }>();
    api.updateProfile.mockReturnValueOnce(save$.asObservable());

    const fixture = TestBed.createComponent(ProfileComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    comp.patchField('full_name', 'Ada Byron');
    // Re-calling loadProfile(false) must NOT overwrite dirty edits.
    vi.mocked(api.getProfile).mockClear();
    state.loadProfile(false);
    expect(api.getProfile).not.toHaveBeenCalled();
    expect(state.profile()?.full_name).toBe('Ada Byron');

    // Type again while save is in flight
    comp.onSave();
    comp.patchField('full_name', 'Ada King');
    save$.next({ status: 'saved' });
    save$.complete();
    expect(state.profile()?.full_name).toBe('Ada King');
    expect(state.isProfileDirty()).toBe(true);
  });

  it('navigates top-level when clicking Re-authenticate after Cloudflare session expiry or when mode is unknown', async () => {
    const auth = TestBed.inject(AuthSessionService);
    const router = TestBed.inject(Router);
    await router.navigateByUrl('/metrics');

    const assignSpy = vi.fn();
    const originalLocation = window.location;
    Object.defineProperty(window, 'location', {
      configurable: true,
      value: { ...originalLocation, assign: assignSpy },
    });

    try {
      const fixture = TestBed.createComponent(App);
      fixture.detectChanges();

      // 1. Active Cloudflare Access session expires -> session() is cleared, then user clicks Re-authenticate.
      api.getAuthSession.mockReturnValueOnce(
        of({
          authenticated: true,
          mode: 'cloudflare_access',
          identity: 'op@example.test',
          expires_at: 9_999_999_999,
          expires_in: 300,
          sign_out_url: '/cdn-cgi/access/logout',
          reauth_url: '/',
        }),
      );
      auth.refreshSession(true);
      auth.handleHttpAuthError(
        new HttpErrorResponse({ status: 401, error: { detail: 'Access JWT expired' } }),
      );
      fixture.detectChanges();

      expect(auth.session()).toBeNull();
      expect(auth.sessionState()).toBe('expired');
      api.getAuthSession.mockClear();

      const reauthBtn = Array.from(
        fixture.nativeElement.querySelectorAll('button') as NodeListOf<HTMLButtonElement>,
      ).find((b) => b.textContent?.includes('Re-authenticate'));
      expect(reauthBtn).toBeTruthy();
      reauthBtn!.click();

      expect(assignSpy).toHaveBeenCalledTimes(1);
      expect(assignSpy).toHaveBeenCalledWith('/metrics');
      expect(api.getAuthSession).not.toHaveBeenCalled();

      // 2. Mode unknown on cold 401 -> clicking Re-authenticate still navigates to the validated route.
      assignSpy.mockClear();
      TestBed.resetTestingModule();
      TestBed.configureTestingModule({
        providers: [
          provideRouter(routes),
          { provide: ApiService, useValue: api },
          {
            provide: NotificationService,
            useValue: {
              notifications: signal([]),
              unreadCount: signal(0),
              streamConnected: signal(false),
              isPaused: signal(false),
              isStopped: signal(false),
              activeJob: signal(null),
              sessionExpired: signal(false),
              connectEventStream: vi.fn(),
              disconnectEventStream: vi.fn(),
              fetchNotifications: vi.fn(),
              acknowledge: vi.fn(),
              acknowledgeAll: vi.fn(),
              subscribeTakeover: vi.fn(() => () => {}),
            },
          },
        ],
      });
      const freshRouter = TestBed.inject(Router);
      await freshRouter.navigateByUrl('/profile');
      const freshAuth = TestBed.inject(AuthSessionService);
      api.getAuthSession.mockReturnValueOnce(
        throwError(() => new HttpErrorResponse({ status: 401, error: { detail: 'Unauthorized' } })),
      );
      const freshFixture = TestBed.createComponent(App);
      freshFixture.detectChanges();
      api.getAuthSession.mockClear();

      const freshBtn = Array.from(
        freshFixture.nativeElement.querySelectorAll('button') as NodeListOf<HTMLButtonElement>,
      ).find((b) => b.textContent?.includes('Re-authenticate'));
      expect(freshBtn).toBeTruthy();
      freshBtn!.click();

      expect(assignSpy).toHaveBeenCalledTimes(1);
      expect(assignSpy).toHaveBeenCalledWith('/profile');
      expect(api.getAuthSession).not.toHaveBeenCalled();

      // 3. Explicit local mode keeps in-place API refresh instead of full page navigation.
      assignSpy.mockClear();
      api.getAuthSession.mockReturnValueOnce(
        of({
          authenticated: true,
          mode: 'local',
          identity: 'Local Operator',
          expires_at: null,
          expires_in: null,
          sign_out_url: null,
          reauth_url: '/',
        }),
      );
      freshAuth.refreshSession(true);
      freshAuth.markSessionExpired('Local expired');
      api.getAuthSession.mockClear();
      freshAuth.reauthenticate('/profile');
      expect(assignSpy).not.toHaveBeenCalled();
      expect(api.getAuthSession).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(window, 'location', {
        configurable: true,
        value: originalLocation,
      });
    }
  });

  it('edits structured salary_expectation object fields without dropping sibling properties and supports legacy strings', async () => {
    const state = TestBed.inject(DashboardStateService);
    const structuredSalary = {
      minimum: 60000,
      desired: 75000,
      currency: 'EUR',
      period: 'yearly',
      equity: '0.5%',
    };
    api.getProfile.mockReturnValueOnce(
      of({
        full_name: 'Ada Lovelace',
        first_name: 'Ada',
        last_name: 'Lovelace',
        email: 'ada@example.test',
        phone: '+40123456789',
        city: 'Bucharest',
        country: 'Romania',
        address: '',
        postal_code: '',
        linkedin_url: 'https://linkedin.com/in/ada',
        github_url: 'https://github.com/ada',
        portfolio_url: 'https://ada.dev',
        languages: 'English',
        current_company: 'Analytical Engines',
        current_title: 'Staff Engineer',
        years_of_experience: '10',
        education_institution: '',
        education_degree: '',
        work_authorization: 'EU',
        sponsorship_required: 'No',
        notice_period: '30 days',
        salary_expectation: structuredSalary as unknown as string,
        willing_to_relocate: 'No',
        remote_preference: 'Remote',
        gender: '',
        veteran_status: '',
        disability_status: '',
      }),
    );

    const fixture = TestBed.createComponent(ProfileComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();
    await fixture.whenStable();

    const desiredInput = fixture.nativeElement.querySelector(
      '#profile-salary-desired',
    ) as HTMLInputElement | null;
    expect(desiredInput).toBeTruthy();
    expect(desiredInput!.value).toBe('75000');

    desiredInput!.value = '82000';
    desiredInput!.dispatchEvent(new Event('input'));
    fixture.detectChanges();

    comp.onSave();
    expect(api.updateProfile).toHaveBeenCalledWith(
      expect.objectContaining({
        salary_expectation: {
          minimum: 60000,
          desired: 82000,
          currency: 'EUR',
          period: 'yearly',
          equity: '0.5%',
        },
      }),
    );

    // Legacy string profiles continue to edit as a plain string separately.
    api.updateProfile.mockClear();
    state.profile.update((prev) => (prev ? { ...prev, salary_expectation: '75000 EUR' } : prev));
    fixture.detectChanges();
    await fixture.whenStable();

    const legacyInput = fixture.nativeElement.querySelector(
      '#profile-salary',
    ) as HTMLInputElement | null;
    expect(legacyInput).toBeTruthy();
    expect(legacyInput!.value).toBe('75000 EUR');
    legacyInput!.value = '82000 EUR';
    legacyInput!.dispatchEvent(new Event('input'));
    fixture.detectChanges();

    comp.onSave();
    expect(api.updateProfile).toHaveBeenCalledWith(
      expect.objectContaining({
        salary_expectation: '82000 EUR',
      }),
    );
  });

  it('validates scraping inputs and navigates to console after start', async () => {
    const router = TestBed.inject(Router);
    const navSpy = vi.spyOn(router, 'navigate').mockResolvedValue(true);
    const fixture = TestBed.createComponent(ScrapingComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    comp.terms.set('   ');
    expect(comp.canStart()).toBe(false);
    comp.terms.set('Rust Engineer');
    comp.limit.set(0);
    expect(comp.canStart()).toBe(false);
    comp.limit.set(25);
    comp.clearSources();
    expect(comp.canStart()).toBe(false);

    comp.toggleSource('greenhouse');
    expect(comp.canStart()).toBe(true);
    comp.submitRun();
    expect(api.runPipeline).toHaveBeenCalledTimes(1);
    expect(navSpy).toHaveBeenCalledWith(['/console']);
  });
});
