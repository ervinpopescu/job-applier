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
    restoreLocalSession: vi.fn(() =>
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
    pruneNonEmea: vi.fn(() => of({ status: 'ok', message: 'Pruned', pruned_count: 0 })),
    updateTrackerStatus: vi.fn(() => of({ status: 'success', updated: true, message: 'Updated' })),
    getDiagnostics: vi.fn(() => of({ diagnostics: {} })),
    updateCoverLetter: vi.fn(() => of({ status: 'success', message: 'Cover letter updated' })),
    regenerateCv: vi.fn(() =>
      of({
        status: 'regenerated',
        cv_filename: 'CV_Acme.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_Acme.pdf',
        cover_letter: '',
        message: 'Tailored CV regenerated.',
      }),
    ),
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
    localStorage.clear();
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
    localStorage.clear();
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
    state.pruneNonEmea('EMEA');

    expect(confirmSpy).toHaveBeenCalledTimes(8);
    expect(state.cancelJobModalId()).toBe('job_1');
    expect(api.deleteApplication).not.toHaveBeenCalled();
    expect(api.clearFailed).not.toHaveBeenCalled();
    expect(api.stopAutomation).not.toHaveBeenCalled();
    expect(api.clearAutomationState).not.toHaveBeenCalled();
    expect(api.skipJob).not.toHaveBeenCalled();
    expect(api.cancelJob).not.toHaveBeenCalled();
    expect(api.pruneDuplicates).not.toHaveBeenCalled();
    expect(api.pruneInactive).not.toHaveBeenCalled();
    expect(api.pruneNonEmea).not.toHaveBeenCalled();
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
    state.confirmCancelJob();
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
    // Simulate db.total_records including 50 dismissed rows (950), while /api/stats.tracker
    // returns the deduplicated union of 900 non-dismissed SQLite rows + 2 disk-only applied rows (902).
    api.getStats.mockReturnValue(
      of({
        pending: 2,
        applied_folders: 302,
        tracker: {
          total_records: 902,
          applied: 302,
          auto_filled: 0,
          skipped: 100,
          failed: 90,
          platforms: { linkedin: 600, greenhouse: 300, Generic: 2 } as Record<string, number>,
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

    // All-time total, applied, and platform breakdown must include the 2 distinct folder-only records (902 / 302).
    expect(comp.rangeStats().total).toBe(902);
    expect(comp.rangeStats().applied).toBe(302);
    expect(comp.rangeStats().failed).toBe(90);
    expect(comp.platformBreakdown()).toEqual([
      expect.objectContaining({ name: 'linkedin', count: 600 }),
      expect.objectContaining({ name: 'greenhouse', count: 300 }),
      expect.objectContaining({ name: 'generic', count: 2 }),
    ]);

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
    // Keep stats pending so the fallback to trackerUnfilteredTotal is exercised directly.
    api.getStats.mockReturnValue(
      new Subject<
        ReturnType<typeof makeApiMock>['getStats'] extends () => import('rxjs').Observable<infer T>
          ? T
          : never
      >().asObservable(),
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

  it('refreshes tracker/stats after status edits, restores selection on error, and disables folder-only edits', async () => {
    const state = TestBed.inject(DashboardStateService);
    const now = Date.now();
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            id: 'app_1',
            timestamp: new Date(now).toISOString(),
            company: 'Acme',
            title: 'Rust Engineer',
            job_url: 'https://boards.greenhouse.io/acme/jobs/1',
            platform: 'greenhouse',
            status: 'failed',
            submission_type: 'manual',
            folder_name: 'app_1',
            state_revision: 1,
          },
          {
            timestamp: new Date(now - 1000).toISOString(),
            company: 'FolderCo',
            title: 'Platform Engineer',
            job_url: 'https://example.test/folder-only',
            platform: 'Generic',
            status: 'applied',
            submission_type: 'folder_applied',
            folder_name: 'FolderCo_Platform_1',
          },
        ],
        total: 2,
        version: 't1',
      }),
    );

    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();
    await fixture.whenStable();

    const selects = Array.from(
      fixture.nativeElement.querySelectorAll('tbody select') as NodeListOf<HTMLSelectElement>,
    );
    expect(selects.length).toBe(2);
    expect(selects[0].disabled).toBe(false);
    expect(selects[1].disabled).toBe(true);

    // Failed API call must restore the select control back to 'failed'.
    api.updateTrackerStatus.mockReturnValueOnce(
      throwError(() => new HttpErrorResponse({ status: 500, error: { detail: 'db locked' } })),
    );
    selects[0].value = 'applied';
    selects[0].dispatchEvent(new Event('change'));
    fixture.detectChanges();
    await fixture.whenStable();
    expect(selects[0].value).toBe('failed');
    expect(state.trackerRecords()[0].status).toBe('failed');

    // Successful status update must refresh tracker, stats, and applications.
    vi.mocked(api.getTracker).mockClear();
    vi.mocked(api.getStats).mockClear();
    vi.mocked(api.getApplications).mockClear();
    selects[0].value = 'applied';
    selects[0].dispatchEvent(new Event('change'));
    fixture.detectChanges();
    expect(api.getTracker).toHaveBeenCalledTimes(1);
    expect(api.getStats).toHaveBeenCalledTimes(1);
    expect(api.getApplications).toHaveBeenCalledTimes(1);
  });

  it('derives Overview tracked total from the deduplicated tracker population without double-counting', () => {
    const state = TestBed.inject(DashboardStateService);
    api.getStats.mockReturnValue(
      of({
        pending: 1,
        applied_folders: 6,
        tracker: {
          total_records: 12,
          applied: 6,
          auto_filled: 0,
          skipped: 1,
          failed: 1,
          platforms: { linkedin: 6, greenhouse: 4, Generic: 2 } as Record<string, number>,
        },
        db: {
          total_records: 10,
          applied: 4,
          auto_filled: 0,
          pending: 4,
          failed: 1,
          skipped: 1,
          platforms: { linkedin: 6, greenhouse: 4 } as Record<string, number>,
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 1 },
      }),
    );
    api.getTracker.mockReturnValue(of({ records: [], total: 12, version: 't1' }));

    state.init();
    state.loadTracker();
    const overviewFixture = TestBed.createComponent(OverviewComponent);
    overviewFixture.detectChanges();
    expect(overviewFixture.nativeElement.textContent).toContain('12 tracked total');

    // Never double-count when tracker matches backend deduplicated stats.
    state.fetchStats().subscribe();
    const metricsFixture = TestBed.createComponent(MetricsComponent);
    metricsFixture.detectChanges();
    expect(metricsFixture.componentInstance.rangeStats().total).toBe(12);
    expect(metricsFixture.componentInstance.rangeStats().applied).toBe(6);
    expect(
      metricsFixture.componentInstance.platformBreakdown().find((p) => p.name === 'generic')?.count,
    ).toBe(2);
  });

  it('reconciles Queue Selected across status and time-range filters so count and payload match visible rows', () => {
    const state = TestBed.inject(DashboardStateService);
    const nowIso = new Date().toISOString();
    const oldIso = new Date(Date.now() - 40 * 24 * 3600 * 1000).toISOString();
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            id: 'recent_1',
            timestamp: nowIso,
            company: 'RecentCo',
            title: 'Engineer',
            job_url: 'https://example.test/recent',
            platform: 'greenhouse',
            status: 'failed',
            submission_type: 'manual',
            folder_name: 'recent_1',
          },
          {
            id: 'old_1',
            timestamp: oldIso,
            company: 'OldCo',
            title: 'Engineer',
            job_url: 'https://example.test/old',
            platform: 'greenhouse',
            status: 'failed',
            submission_type: 'manual',
            folder_name: 'old_1',
          },
        ],
        total: 2,
        version: 't1',
      }),
    );

    const fixture = TestBed.createComponent(MetricsComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    comp.toggleSelectAll();
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Queue Selected (2)');

    // Switching to 24h leaves only recent_1 visible: button count and payload must match visible rows.
    const rangeBtn24h = Array.from(
      fixture.nativeElement.querySelectorAll('button') as NodeListOf<HTMLButtonElement>,
    ).find((b) => b.textContent?.trim() === '24h');
    rangeBtn24h!.click();
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Queue Selected (1)');

    const queueSelectedBtn = Array.from(
      fixture.nativeElement.querySelectorAll('button') as NodeListOf<HTMLButtonElement>,
    ).find((b) => b.textContent?.includes('Queue Selected'));
    queueSelectedBtn!.click();
    expect(api.batchRequeue).toHaveBeenCalledWith({
      items: [expect.objectContaining({ job_url: 'https://example.test/recent' })],
    });

    // Selecting again and switching status filter must clear selections so Queue Selected hides.
    comp.toggleSelectAll();
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Queue Selected (1)');

    api.getTracker.mockReturnValue(of({ records: [], total: 0, version: 't2' }));
    const filterSelect = fixture.nativeElement.querySelector(
      'select[aria-label="Filter tracker by status"]',
    ) as HTMLSelectElement;
    filterSelect.value = 'applied';
    filterSelect.dispatchEvent(new Event('change'));
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).not.toContain('Queue Selected');
  });

  it('ignores late cover-letter saves for closed or switched modals and preserves mid-save edits', () => {
    const state = TestBed.inject(DashboardStateService);
    const save1$ = new Subject<{ status: string; message: string }>();
    api.updateCoverLetter.mockReturnValueOnce(save1$.asObservable());

    // Case 1: edits typed while save is in flight must not be marked as saved.
    state.openReviewModal('app_1');
    state.coverLetterDraft.set('Saved draft v1');
    state.saveCoverLetter();
    state.coverLetterDraft.set('Unsaved draft v2');
    save1$.next({ status: 'success', message: 'Saved' });
    save1$.complete();
    expect(state.selectedApp()?.cover_letter).toBe('Saved draft v1');
    expect(state.coverLetterDraft()).toBe('Unsaved draft v2');

    // Case 2: closing modal while save is in flight must not reopen app_1.
    const save2$ = new Subject<{ status: string; message: string }>();
    api.updateCoverLetter.mockReturnValueOnce(save2$.asObservable());
    state.saveCoverLetter();
    state.closeReviewModal();
    save2$.next({ status: 'success', message: 'Saved' });
    save2$.complete();
    expect(state.selectedApp()).toBeNull();

    // Case 3: switching to app_2 while app_1 save is in flight must not clobber app_2.
    const save3$ = new Subject<{ status: string; message: string }>();
    api.updateCoverLetter.mockReturnValueOnce(save3$.asObservable());
    state.openReviewModal('app_1');
    state.coverLetterDraft.set('App 1 draft');
    state.saveCoverLetter();
    api.getApplication.mockReturnValueOnce(
      of({
        id: 'app_2',
        company: 'Beta',
        title: 'SRE',
        job_url: 'https://example.test/beta',
        cv_filename: 'CV_Beta.pdf',
        cv_pdf_url: '/files/applications/app_2/CV_Beta.pdf',
        cover_letter: 'App 2 letter',
        tailored_resume: {},
        bookmarklet: '',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      }),
    );
    state.openReviewModal('app_2');
    save3$.next({ status: 'success', message: 'Saved' });
    save3$.complete();
    expect(state.selectedApp()?.id).toBe('app_2');
    expect(state.selectedApp()?.cover_letter).toBe('App 2 letter');
    expect(state.coverLetterDraft()).toBe('App 2 letter');
  });

  it('reloads application detail on CV regeneration without clearing PDF link or unsaved cover letter', () => {
    const state = TestBed.inject(DashboardStateService);
    state.openReviewModal('app_1');
    state.coverLetterDraft.set('My unsaved edits');

    // Simulate backend returning pdf_path only or regenerated metadata, then fresh detail reload.
    api.regenerateCv.mockReturnValueOnce(
      of({
        status: 'regenerated',
        pdf_path: '/tmp/output/applications/app_1/CV_Acme.pdf',
      } as unknown as {
        status: string;
        cv_filename: string;
        cv_pdf_url: string;
        cover_letter: string;
        message: string;
      }),
    );
    api.getApplication.mockReturnValueOnce(
      of({
        id: 'app_1',
        company: 'Acme',
        title: 'Staff Rust Engineer',
        job_url: 'https://boards.greenhouse.io/acme/jobs/1',
        cv_filename: 'CV_Acme_Regenerated.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_Acme_Regenerated.pdf',
        cover_letter: 'Server cover letter',
        tailored_resume: {},
        bookmarklet: 'javascript:void(0)',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      }),
    );

    state.regenerateCv('app_1');
    expect(state.selectedApp()?.cv_filename).toBe('CV_Acme_Regenerated.pdf');
    expect(state.selectedApp()?.cv_pdf_url).toBe(
      '/files/applications/app_1/CV_Acme_Regenerated.pdf',
    );
    expect(state.coverLetterDraft()).toBe('My unsaved edits');
  });

  it('focuses main content on skip link click without navigating away from the active route', async () => {
    const router = TestBed.inject(Router);
    await router.navigateByUrl('/metrics');
    const fixture = TestBed.createComponent(App);
    fixture.detectChanges();
    await fixture.whenStable();

    const skipLink = fixture.nativeElement.querySelector(
      'a[href="#main-content"]',
    ) as HTMLAnchorElement;
    const mainEl = fixture.nativeElement.querySelector('#main-content') as HTMLElement;
    expect(skipLink).toBeTruthy();
    expect(mainEl).toBeTruthy();

    const focusSpy = vi.spyOn(mainEl, 'focus');
    const clickEvent = new MouseEvent('click', { bubbles: true, cancelable: true });
    skipLink.dispatchEvent(clickEvent);
    fixture.detectChanges();

    expect(clickEvent.defaultPrevented).toBe(true);
    expect(focusSpy).toHaveBeenCalledTimes(1);
    expect(router.url).toBe('/metrics');
    expect(mainEl.getAttribute('tabindex')).toBe('-1');
  });

  it('shows Public fields preview wording and explicit approved-answer scope labels', () => {
    const profileFixture = TestBed.createComponent(ProfileComponent);
    profileFixture.detectChanges();
    const profileText = profileFixture.nativeElement.textContent as string;
    expect(profileText).toContain('Public fields preview');
    expect(profileText).not.toContain('Zero-PII Allowlist Verified');
    expect(profileText).toContain('email, phone');

    const state = TestBed.inject(DashboardStateService);
    const appFixture = TestBed.createComponent(App);
    state.openResolveModal('job_1', 'work_auth');
    appFixture.detectChanges();
    const scopeSelect = appFixture.nativeElement.querySelector(
      '#resolve-scope',
    ) as HTMLSelectElement;
    expect(scopeSelect).toBeTruthy();
    const options = Array.from(scopeSelect.options).map((o) => o.textContent?.trim() || '');
    expect(options.some((t) => t.startsWith('global'))).toBe(true);
    expect(options.some((t) => t.startsWith('employer'))).toBe(true);
    expect(options.some((t) => t.startsWith('job'))).toBe(true);
  });

  it('ignores older failed status edit after a newer status edit supersedes it', () => {
    const state = TestBed.inject(DashboardStateService);
    const req1$ = new Subject<{ status: string; updated: boolean; message: string }>();
    const req2$ = new Subject<{ status: string; updated: boolean; message: string }>();
    api.updateTrackerStatus
      .mockReturnValueOnce(req1$.asObservable())
      .mockReturnValueOnce(req2$.asObservable());
    api.getTracker.mockReturnValueOnce(
      of({
        records: [
          {
            id: 'app_1',
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'SRE',
            job_url: 'https://example.test/race-1',
            platform: 'greenhouse',
            status: 'failed',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 1,
        version: 't1',
      }),
    );

    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();

    const selectEl = fixture.nativeElement.querySelector('tbody select') as HTMLSelectElement;
    // Rapidly change failed -> applied (req1), then applied -> interviewing (req2).
    selectEl.value = 'applied';
    selectEl.dispatchEvent(new Event('change'));
    fixture.detectChanges();

    selectEl.value = 'interviewing';
    selectEl.dispatchEvent(new Event('change'));
    fixture.detectChanges();

    // Second POST waits until the first settles; a failed first POST must not roll back.
    expect(api.updateTrackerStatus).toHaveBeenCalledTimes(1);
    expect(api.updateTrackerStatus).toHaveBeenLastCalledWith(
      'https://example.test/race-1',
      'applied',
      '',
      'app_1',
    );
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            id: 'app_1',
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'SRE',
            job_url: 'https://example.test/race-1',
            platform: 'greenhouse',
            status: 'interviewing',
            submission_type: 'manual',
            folder_name: 'app_1',
          },
        ],
        total: 1,
        version: 't2',
      }),
    );
    req1$.error(new HttpErrorResponse({ status: 500, error: { detail: 'first failure' } }));
    fixture.detectChanges();
    expect(state.trackerRecords()[0].status).toBe('interviewing');
    expect(api.updateTrackerStatus).toHaveBeenCalledTimes(2);
    expect(api.updateTrackerStatus).toHaveBeenLastCalledWith(
      'https://example.test/race-1',
      'interviewing',
      '',
      'app_1',
    );

    req2$.next({ status: 'success', updated: true, message: 'Updated' });
    req2$.complete();
    fixture.detectChanges();

    expect(state.trackerRecords()[0].status).toBe('interviewing');
    expect(selectEl.value).toBe('interviewing');
  });

  it('prevents selecting or queueing stale rows while a tracker filter reload is in flight', () => {
    const state = TestBed.inject(DashboardStateService);
    const failedRow = {
      id: 'f1',
      timestamp: new Date().toISOString(),
      company: 'FailCo',
      title: 'Engineer',
      job_url: 'https://example.test/failed-1',
      platform: 'greenhouse',
      status: 'failed',
      submission_type: 'manual',
      folder_name: 'f1',
    };
    const appliedRow = {
      ...failedRow,
      id: 'a1',
      company: 'AppCo',
      job_url: 'https://example.test/applied-1',
      status: 'applied',
    };
    api.getTracker.mockReturnValueOnce(of({ records: [failedRow], total: 1, version: 't1' }));

    const fixture = TestBed.createComponent(MetricsComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();

    // Switch filter to applied while keeping the request pending.
    const pendingApplied$ = new Subject<{
      records: Array<typeof appliedRow>;
      total: number;
      version: string;
    }>();
    api.getTracker.mockReturnValueOnce(pendingApplied$.asObservable());
    state.setTrackerFilter('applied');
    fixture.detectChanges();

    const rowCheckbox = fixture.nativeElement.querySelector(
      'tbody input[type="checkbox"]',
    ) as HTMLInputElement;
    expect(rowCheckbox.disabled).toBe(true);

    comp.toggleRowSelection(failedRow);
    comp.toggleSelectAll();
    state.sendSelectedTrackerToQueue([failedRow]);
    expect(api.batchRequeue).not.toHaveBeenCalled();

    // Once the applied response arrives, selection works on the loaded rows.
    pendingApplied$.next({ records: [appliedRow], total: 1, version: 't2' });
    pendingApplied$.complete();
    fixture.detectChanges();

    const nextCheckbox = fixture.nativeElement.querySelector(
      'tbody input[type="checkbox"]',
    ) as HTMLInputElement;
    expect(nextCheckbox.disabled).toBe(false);
    comp.toggleRowSelection(appliedRow);
    fixture.detectChanges();
    expect(fixture.nativeElement.textContent).toContain('Queue Selected (1)');
  });

  it('includes folder-only rows in Overview Applied card and ignores stale trackerUnfilteredTotal', () => {
    const state = TestBed.inject(DashboardStateService);
    api.getStats.mockReturnValue(
      of({
        pending: 1,
        applied_folders: 6,
        tracker: {
          total_records: 12,
          applied: 6,
          auto_filled: 0,
          skipped: 1,
          failed: 1,
          platforms: { linkedin: 6, greenhouse: 4, Generic: 2 } as Record<string, number>,
        },
        db: {
          total_records: 10,
          applied: 4,
          auto_filled: 0,
          pending: 4,
          failed: 1,
          skipped: 1,
          platforms: { linkedin: 6, greenhouse: 4 } as Record<string, number>,
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 1 },
      }),
    );
    api.getTracker.mockReturnValue(of({ records: [], total: 15, version: 't1' }));

    state.init();
    state.loadTracker();
    // Stale tracker total (15) must NOT inflate stats.tracker (12) into 9 applied / 5 generic.
    const overviewFixture = TestBed.createComponent(OverviewComponent);
    overviewFixture.detectChanges();
    const overviewText = overviewFixture.nativeElement.textContent as string;
    expect(overviewText).toContain('12 tracked total');
    expect(overviewText).toMatch(/Applied\s*6\s*12 tracked total/);

    const metricsFixture = TestBed.createComponent(MetricsComponent);
    metricsFixture.detectChanges();
    expect(metricsFixture.componentInstance.rangeStats().total).toBe(12);
    expect(metricsFixture.componentInstance.rangeStats().applied).toBe(6);
    expect(
      metricsFixture.componentInstance.platformBreakdown().find((p) => p.name === 'generic')?.count,
    ).toBe(2);
  });

  it('updates clean cover-letter on CV regen and ignores delayed regen detail after modal reopen', () => {
    const state = TestBed.inject(DashboardStateService);
    // Case A: clean editor must update to the regenerated cover letter.
    state.openReviewModal('app_1');
    expect(state.coverLetterDraft()).toBe('Private cover letter text');

    api.regenerateCv.mockReturnValueOnce(
      of({
        status: 'regenerated',
        cv_filename: 'CV_2.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
        cover_letter: 'Regenerated letter',
        message: 'Tailored CV regenerated.',
      }),
    );
    api.getApplication.mockReturnValueOnce(
      of({
        id: 'app_1',
        company: 'Acme',
        title: 'Staff Rust Engineer',
        job_url: 'https://boards.greenhouse.io/acme/jobs/1',
        cv_filename: 'CV_2.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
        cover_letter: 'Regenerated letter',
        tailored_resume: {},
        bookmarklet: 'javascript:void(0)',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      }),
    );
    state.regenerateCv('app_1');
    expect(state.coverLetterDraft()).toBe('Regenerated letter');

    // Case B: delayed detail response from an earlier modal open must be ignored after reopen.
    const delayedDetail$ = new Subject<{
      id: string;
      company: string;
      title: string;
      job_url: string;
      cv_filename: string;
      cv_pdf_url: string;
      cover_letter: string;
      tailored_resume: Record<string, unknown>;
      bookmarklet: string;
      proof_screenshot_url: string;
      fail_screenshot_url: string;
    }>();
    api.regenerateCv.mockReturnValueOnce(
      of({
        status: 'regenerated',
        cv_filename: 'CV_3.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_3.pdf',
        cover_letter: '',
        message: 'Tailored CV regenerated.',
      }),
    );
    api.getApplication.mockReturnValueOnce(delayedDetail$.asObservable());
    state.regenerateCv('app_1');

    // Close and reopen the SAME application, then type a new edit.
    state.closeReviewModal();
    api.getApplication.mockReturnValueOnce(
      of({
        id: 'app_1',
        company: 'Acme',
        title: 'Staff Rust Engineer',
        job_url: 'https://boards.greenhouse.io/acme/jobs/1',
        cv_filename: 'CV_3.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_3.pdf',
        cover_letter: 'Fresh reopened letter',
        tailored_resume: {},
        bookmarklet: 'javascript:void(0)',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      }),
    );
    state.openReviewModal('app_1');
    state.coverLetterDraft.set('Fresh reopened letter');

    // Delayed detail from the previous modal session arrives and must be ignored.
    delayedDetail$.next({
      id: 'app_1',
      company: 'Acme',
      title: 'Staff Rust Engineer',
      job_url: 'https://boards.greenhouse.io/acme/jobs/1',
      cv_filename: 'CV_STALE.pdf',
      cv_pdf_url: '/files/applications/app_1/CV_STALE.pdf',
      cover_letter: 'Stale regen letter',
      tailored_resume: {},
      bookmarklet: 'javascript:void(0)',
      proof_screenshot_url: '',
      fail_screenshot_url: '',
    });
    delayedDetail$.complete();

    expect(state.selectedApp()?.cv_filename).toBe('CV_3.pdf');
    expect(state.selectedApp()?.cover_letter).toBe('Fresh reopened letter');
    expect(state.coverLetterDraft()).toBe('Fresh reopened letter');
  });

  it('guards Queue Selected, Queue All, and Load More while a tracker filter reload is in flight', () => {
    const state = TestBed.inject(DashboardStateService);
    const makeRow = (id: string, status: string) => ({
      id,
      timestamp: new Date().toISOString(),
      company: 'Acme',
      title: 'Engineer',
      job_url: `https://example.test/${id}`,
      platform: 'greenhouse',
      status,
      submission_type: 'manual',
      folder_name: id,
    });
    const staleRow = makeRow('r1', 'failed');
    const freshRow = makeRow('r2', 'applied');
    api.getTracker.mockReturnValueOnce(of({ records: [staleRow], total: 5, version: 't1' }));

    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();
    expect(state.canLoadMoreTracker()).toBe(true);

    // Switch All -> failed -> All while both requests stay in flight.
    type TrackerPage = { records: Array<typeof staleRow>; total: number; version: string };
    const reqFailed$ = new Subject<TrackerPage>();
    const reqAll2$ = new Subject<TrackerPage>();
    api.getTracker.mockReturnValueOnce(reqFailed$.asObservable());
    state.setTrackerFilter('failed');
    api.getTracker.mockReturnValueOnce(reqAll2$.asObservable());
    state.setTrackerFilter('');
    fixture.detectChanges();

    const trackerCallsBefore = api.getTracker.mock.calls.length;
    expect(state.isLoadingTracker()).toBe(true);
    expect(state.isTrackerFilterTransitioning()).toBe(true);
    expect(state.canLoadMoreTracker()).toBe(false);

    state.selectedTrackerKeys.set(new Set([state.trackerRowKey(staleRow)]));
    state.sendSelectedTrackerToQueue([staleRow]);
    state.sendAllTrackerToQueue([staleRow], 'All time');
    state.loadMoreTracker();
    expect(api.batchRequeue).not.toHaveBeenCalled();
    expect(api.getTracker.mock.calls.length).toBe(trackerCallsBefore);

    // Resolving the superseded failed response must keep the guards active.
    reqFailed$.next({ records: [staleRow], total: 1, version: 't2' });
    reqFailed$.complete();
    expect(state.isLoadingTracker()).toBe(true);
    expect(state.canLoadMoreTracker()).toBe(false);

    // Resolving the latest response re-enables pagination.
    reqAll2$.next({ records: [freshRow], total: 5, version: 't3' });
    reqAll2$.complete();
    fixture.detectChanges();
    expect(state.isLoadingTracker()).toBe(false);
    expect(state.canLoadMoreTracker()).toBe(true);
  });

  it('serializes and coalesces rapid status edits per row and reloads persisted status on failure', () => {
    const state = TestBed.inject(DashboardStateService);
    type StatusRes = { status: string; updated: boolean; message: string };
    const req1$ = new Subject<StatusRes>();
    const req2$ = new Subject<StatusRes>();
    const req3$ = new Subject<StatusRes>();
    api.updateTrackerStatus
      .mockReturnValueOnce(req1$.asObservable())
      .mockReturnValueOnce(req2$.asObservable())
      .mockReturnValueOnce(req3$.asObservable());
    const url = 'https://example.test/rollback-1';
    const baseRow = {
      id: 'rb1',
      timestamp: new Date().toISOString(),
      company: 'Acme',
      title: 'SRE',
      job_url: url,
      platform: 'greenhouse',
      status: 'failed',
      submission_type: 'manual',
      folder_name: 'rb1',
    };
    state.trackerRecords.set([baseRow]);

    // Rapid edits while req1 is in flight coalesce to the latest target.
    state.updateTrackerStatus(url, 'applied');
    state.updateTrackerStatus(url, 'skipped');
    let restored2: string | undefined;
    state.updateTrackerStatus(url, 'interviewing', { onError: (val) => (restored2 = val) });
    expect(api.updateTrackerStatus).toHaveBeenCalledTimes(1);
    expect(api.updateTrackerStatus).toHaveBeenNthCalledWith(1, url, 'applied', '', 'rb1');

    // Only after req1 succeeds is the coalesced interviewing POST sent.
    req1$.next({ status: 'success', updated: true, message: 'Updated' });
    req1$.complete();
    expect(api.updateTrackerStatus).toHaveBeenCalledTimes(2);
    expect(api.updateTrackerStatus).toHaveBeenNthCalledWith(2, url, 'interviewing', '', 'rb1');

    // If req2 fails, restore confirmed 'applied' and reload the persisted server status.
    api.getTracker.mockClear();
    api.getTracker.mockReturnValueOnce(
      of({
        records: [{ ...baseRow, status: 'rejected' }],
        total: 1,
        version: 't2',
      }),
    );
    req2$.error(new HttpErrorResponse({ status: 500, error: { detail: 'boom' } }));
    expect(restored2).toBe('applied');
    expect(api.getTracker).toHaveBeenCalledTimes(1);
    expect(state.trackerRecords()[0].status).toBe('rejected');

    // A subsequent edit is not blocked and uses the reloaded baseline on failure.
    api.getTracker.mockReturnValueOnce(
      of({
        records: [{ ...baseRow, status: 'rejected' }],
        total: 1,
        version: 't3',
      }),
    );
    let restored3: string | undefined;
    state.updateTrackerStatus(url, 'offered', { onError: (val) => (restored3 = val) });
    expect(api.updateTrackerStatus).toHaveBeenCalledTimes(3);
    req3$.error(new HttpErrorResponse({ status: 500, error: { detail: 'boom again' } }));
    expect(restored3).toBe('rejected');
    expect(state.trackerRecords()[0].status).toBe('rejected');
  });

  it('invalidates pending CV regen detail load when cover-letter save succeeds', () => {
    const state = TestBed.inject(DashboardStateService);
    state.openReviewModal('app_1');

    type Detail = {
      id: string;
      company: string;
      title: string;
      job_url: string;
      cv_filename: string;
      cv_pdf_url: string;
      cover_letter: string;
      tailored_resume: Record<string, unknown>;
      bookmarklet: string;
      proof_screenshot_url: string;
      fail_screenshot_url: string;
    };
    const delayedDetail$ = new Subject<Detail>();
    api.regenerateCv.mockReturnValueOnce(
      of({
        status: 'regenerated',
        cv_filename: 'CV_2.pdf',
        cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
        cover_letter: '',
        message: 'Tailored CV regenerated.',
      }),
    );
    api.getApplication.mockReturnValueOnce(delayedDetail$.asObservable());
    state.regenerateCv('app_1');

    state.coverLetterDraft.set('Freshly saved letter');
    state.saveCoverLetter();
    expect(state.selectedApp()?.cover_letter).toBe('Freshly saved letter');

    delayedDetail$.next({
      id: 'app_1',
      company: 'Acme',
      title: 'Staff Rust Engineer',
      job_url: 'https://boards.greenhouse.io/acme/jobs/1',
      cv_filename: 'CV_2.pdf',
      cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
      cover_letter: 'Stale regen letter',
      tailored_resume: {},
      bookmarklet: 'javascript:void(0)',
      proof_screenshot_url: '',
      fail_screenshot_url: '',
    });
    delayedDetail$.complete();

    expect(state.selectedApp()?.cover_letter).toBe('Freshly saved letter');
    expect(state.coverLetterDraft()).toBe('Freshly saved letter');
  });

  it('preserves freshly saved cover letter when a delayed CV regen POST resolves', () => {
    const state = TestBed.inject(DashboardStateService);
    state.openReviewModal('app_1');

    const regenPost$ = new Subject<{
      status: string;
      cv_filename: string;
      cv_pdf_url: string;
      cover_letter: string;
      message: string;
    }>();
    const delayedDetail$ = new Subject<{
      id: string;
      company: string;
      title: string;
      job_url: string;
      cv_filename: string;
      cv_pdf_url: string;
      cover_letter: string;
      tailored_resume: Record<string, unknown>;
      bookmarklet: string;
      proof_screenshot_url: string;
      fail_screenshot_url: string;
    }>();
    api.regenerateCv.mockReturnValueOnce(regenPost$.asObservable());
    state.regenerateCv('app_1');

    // Save succeeds while the regeneration POST is still in flight.
    state.coverLetterDraft.set('Saved during regen');
    state.saveCoverLetter();
    expect(state.selectedApp()?.cover_letter).toBe('Saved during regen');

    // Delayed POST resolves while the follow-up detail GET remains pending.
    api.getApplication.mockReturnValueOnce(delayedDetail$.asObservable());
    regenPost$.next({
      status: 'regenerated',
      cv_filename: 'CV_2.pdf',
      cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
      cover_letter: 'Stale regen letter',
      message: 'Tailored CV regenerated.',
    });
    regenPost$.complete();

    expect(state.selectedApp()?.cv_filename).toBe('CV_2.pdf');
    expect(state.selectedApp()?.cover_letter).toBe('Saved during regen');
    expect(state.coverLetterDraft()).toBe('Saved during regen');

    // Follow-up detail GET must also keep the saved baseline and draft.
    delayedDetail$.next({
      id: 'app_1',
      company: 'Acme',
      title: 'Staff Rust Engineer',
      job_url: 'https://boards.greenhouse.io/acme/jobs/1',
      cv_filename: 'CV_2.pdf',
      cv_pdf_url: '/files/applications/app_1/CV_2.pdf',
      cover_letter: 'Stale regen letter',
      tailored_resume: {},
      bookmarklet: 'javascript:void(0)',
      proof_screenshot_url: '',
      fail_screenshot_url: '',
    });
    delayedDetail$.complete();

    expect(state.selectedApp()?.cv_filename).toBe('CV_2.pdf');
    expect(state.selectedApp()?.cover_letter).toBe('Saved during regen');
    expect(state.coverLetterDraft()).toBe('Saved during regen');
    expect(api.regenerateCv).toHaveBeenLastCalledWith('app_1', 'Private cover letter text');
  });

  it('keys status edits, refresh preservation, and rollback by tracker record ID across URL variants', () => {
    const state = TestBed.inject(DashboardStateService);
    type StatusRes = { status: string; updated: boolean; message: string };
    const reqA$ = new Subject<StatusRes>();
    const reqB$ = new Subject<StatusRes>();
    api.updateTrackerStatus
      .mockReturnValueOnce(reqA$.asObservable())
      .mockReturnValueOnce(reqB$.asObservable());
    const rowA = {
      id: 'id_a',
      timestamp: new Date().toISOString(),
      company: 'Acme',
      title: 'SRE',
      job_url: 'https://example.test/job?ref=a',
      platform: 'greenhouse',
      status: 'pending',
      submission_type: 'manual',
      folder_name: '',
    };
    const rowB = {
      ...rowA,
      id: 'id_b',
      job_url: 'https://example.test/job?ref=b',
    };
    const rowDup = {
      ...rowA,
      id: 'id_dup',
    };
    state.trackerRecords.set([rowA, rowB, rowDup]);

    state.updateTrackerStatus(rowA.job_url, 'applied', { appId: 'id_a' });
    state.updateTrackerStatus(rowB.job_url, 'interviewing', { appId: 'id_b' });
    expect(api.updateTrackerStatus).toHaveBeenNthCalledWith(1, rowA.job_url, 'applied', '', 'id_a');
    expect(api.updateTrackerStatus).toHaveBeenNthCalledWith(
      2,
      rowB.job_url,
      'interviewing',
      '',
      'id_b',
    );
    expect(state.trackerRecords().map((r) => r.status)).toEqual([
      'applied',
      'interviewing',
      'pending',
    ]);

    // When A completes and reloads stale B from server, B keeps its in-flight optimistic status.
    api.getTracker.mockReturnValueOnce(
      of({ records: [{ ...rowA, status: 'applied' }, rowB, rowDup], total: 3, version: 'v2' }),
    );
    reqA$.next({ status: 'success', updated: true, message: 'Updated' });
    reqA$.complete();
    expect(state.trackerRecords().map((r) => r.status)).toEqual([
      'applied',
      'interviewing',
      'pending',
    ]);

    // When B fails, only B rolls back.
    api.getTracker.mockReturnValueOnce(
      of({ records: [{ ...rowA, status: 'applied' }, rowB, rowDup], total: 3, version: 'v3' }),
    );
    reqB$.error(new HttpErrorResponse({ status: 500, error: { detail: 'fail' } }));
    expect(state.trackerRecords().map((r) => r.status)).toEqual(['applied', 'pending', 'pending']);
  });

  it('preserves exact opaque tracker IDs with surrounding whitespace', () => {
    const state = TestBed.inject(DashboardStateService);
    type StatusRes = { status: string; updated: boolean; message: string };
    const req$ = new Subject<StatusRes>();
    api.updateTrackerStatus.mockReturnValueOnce(req$.asObservable());
    const rowPlain = {
      id: 'one',
      timestamp: new Date().toISOString(),
      company: 'Acme',
      title: 'SRE',
      job_url: 'https://example.test/u/1',
      platform: 'greenhouse',
      status: 'pending',
      submission_type: 'manual',
      folder_name: '',
    };
    const rowPadded = {
      ...rowPlain,
      id: 'one ',
      job_url: 'https://example.test/u/2',
    };
    state.trackerRecords.set([rowPlain, rowPadded]);

    state.updateTrackerStatus(rowPadded.job_url, 'applied', { appId: 'one ' });
    expect(api.updateTrackerStatus).toHaveBeenCalledWith(rowPadded.job_url, 'applied', '', 'one ');
    expect(state.trackerRecords().map((r) => [r.id, r.status])).toEqual([
      ['one', 'pending'],
      ['one ', 'applied'],
    ]);

    api.getTracker.mockReturnValueOnce(
      of({ records: [rowPlain, rowPadded], total: 2, version: 'v2' }),
    );
    req$.error(new HttpErrorResponse({ status: 500, error: { detail: 'fail' } }));
    expect(state.trackerRecords().map((r) => [r.id, r.status])).toEqual([
      ['one', 'pending'],
      ['one ', 'pending'],
    ]);
  });

  it('opens dashboard diagnostics by app ID without falling back to raw folder names', () => {
    const baseItem = {
      company: 'Acme',
      title: 'Engineer',
      cv_filename: 'CV.pdf',
      has_cover_letter: false,
      cover_letter_preview: '',
      pdf_url: '',
      created_at: '2026-01-01T10:00:00Z',
      platform: 'greenhouse',
      status: 'pending',
      job_id: 'j1',
      job_state: 'ready',
    };
    api.getApplications.mockReturnValueOnce(
      of({
        items: [
          {
            ...baseItem,
            id: 'app_owned',
            job_url: 'https://example.test/1',
            folder_name: 'Shared',
          },
          { ...baseItem, id: 'Shared', job_url: 'https://example.test/2', folder_name: '' },
        ],
        total: 2,
        version: 'v1',
        counts: {
          all: 2,
          queued: 2,
          action_required: 0,
          pending: 2,
          applied: 0,
          skipped: 0,
          failed: 0,
        },
      }),
    );
    const state = TestBed.inject(DashboardStateService);
    state.loadApplications();
    const overview = TestBed.createComponent(OverviewComponent);
    overview.detectChanges();
    const overviewBtns = Array.from(
      overview.nativeElement.querySelectorAll(
        'button[aria-label="Inspect diagnostics"]',
      ) as NodeListOf<HTMLButtonElement>,
    );
    expect(overviewBtns.length).toBe(1);
    overviewBtns[0].click();
    expect(api.getDiagnostics).toHaveBeenLastCalledWith('app_owned');

    api.getTracker.mockReturnValueOnce(
      of({
        records: [
          {
            id: 'app_applied',
            timestamp: new Date().toISOString(),
            company: 'Acme',
            title: 'Engineer',
            job_url: 'https://example.test/1',
            platform: 'greenhouse',
            status: 'applied',
            submission_type: 'manual',
            folder_name: 'Shared',
          },
          {
            timestamp: new Date().toISOString(),
            company: 'FolderCo',
            title: 'SRE',
            job_url: 'https://example.test/folder',
            platform: 'Generic',
            status: 'applied',
            submission_type: 'folder_applied',
            folder_name: 'Shared',
          },
        ],
        total: 2,
        version: 't1',
      }),
    );
    const metrics = TestBed.createComponent(MetricsComponent);
    metrics.detectChanges();
    const metricBtns = Array.from(
      metrics.nativeElement.querySelectorAll('tbody button') as NodeListOf<HTMLButtonElement>,
    ).filter((btn) => btn.textContent?.trim() === 'Diagnostics');
    expect(metricBtns.length).toBe(2);
    metricBtns[0].click();
    expect(api.getDiagnostics).toHaveBeenLastCalledWith('app_applied');
    metricBtns[1].click();
    expect(api.getDiagnostics).toHaveBeenLastCalledWith('Shared', 'applied');
  });
});
