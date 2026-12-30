import { HttpErrorResponse } from '@angular/common/http';
import { signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { provideRouter, Router } from '@angular/router';
import { of, throwError } from 'rxjs';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from './app';
import { routes } from './app.routes';
import { DashboardOverlaysComponent } from './components/dashboard-overlays.component';
import { MetricsComponent } from './features/metrics/metrics.component';
import { OverviewComponent } from './features/overview/overview.component';
import { ProfileComponent } from './features/profile/profile.component';
import type { AuthSessionStatus } from './models/types';
import { ApiService } from './services/api.service';
import { AuthSessionService } from './services/auth-session.service';
import { DashboardStateService } from './services/dashboard-state.service';
import { NotificationService } from './services/notification.service';

function makeApiMock() {
  return {
    resolveUrl: vi.fn((p: string) => p),
    getExportUrl: vi.fn(() => '/api/export'),
    getTrackerExportCsvUrl: vi.fn(() => '/api/tracker/export'),
    getStats: vi.fn(() =>
      of({
        pending: 0,
        applied_folders: 0,
        tracker: {
          total_records: 2,
          applied: 0,
          auto_filled: 0,
          skipped: 0,
          failed: 2,
          platforms: {},
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 0 },
      }),
    ),
    getApplications: vi.fn(() =>
      of({
        items: [],
        total: 0,
        version: 'v1',
        counts: {
          all: 2,
          queued: 0,
          action_required: 0,
          pending: 0,
          applied: 0,
          skipped: 0,
          failed: 2,
        },
      }),
    ),
    getApplication: vi.fn(() =>
      of({
        id: 'app_1',
        company: 'Acme',
        title: 'Engineer',
        job_url: 'URL not found',
        cv_filename: 'CV.pdf',
        cv_pdf_url: '/files/applications/app_1/CV.pdf',
        cover_letter: 'Hello',
        tailored_resume: {},
        bookmarklet: '',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
        notes: 'Initial note',
        status: 'applied',
        platform: 'Greenhouse',
        submission_type: 'manual',
      }),
    ),
    updateApplicationNotes: vi.fn((_id: string, notes: string) =>
      of({ status: 'success', notes, state_revision: 2, message: 'Notes saved' }),
    ),
    markDone: vi.fn(() => of({ status: 'success', message: 'Moved to applied' })),
    getApplicationAutomationStatus: vi.fn(() => of({ app_id: 'app_1', jobs: [] })),
    getApplicationAutomationEvents: vi.fn(() =>
      of({ app_id: 'app_1', events: [], next_after: 0, has_more: false }),
    ),
    getTracker: vi.fn(() =>
      of({
        records: [
          {
            id: 'r1',
            timestamp: '2026-12-30T10:15:00.123456Z',
            company: 'A',
            title: 'T',
            job_url: 'https://example.test/1',
            platform: 'greenhouse',
            status: 'failed_retryable',
            submission_type: 'manual',
          },
          {
            id: 'r2',
            timestamp: '2026-12-30 11:20:00',
            company: 'B',
            title: 'T',
            job_url: 'https://example.test/2',
            platform: 'greenhouse',
            status: 'failed_permanent',
            submission_type: 'manual',
          },
          {
            id: 'r3',
            timestamp: '2026-12-30T12:00:00Z',
            company: 'C',
            title: 'T',
            job_url: 'https://example.test/3',
            platform: 'greenhouse',
            status: 'ready',
            submission_type: 'manual',
          },
          {
            id: 'r4',
            timestamp: '2026-12-30T12:05:00Z',
            company: 'D',
            title: 'T',
            job_url: 'https://example.test/4',
            platform: 'greenhouse',
            status: 'manual',
            submission_type: 'manual',
          },
          {
            id: 'r5',
            timestamp: '2026-12-30T12:10:00Z',
            company: 'E',
            title: 'T',
            job_url: 'https://example.test/5',
            platform: 'greenhouse',
            status: 'unknown_question',
            submission_type: 'manual',
          },
        ],
        total: 5,
        version: 't1',
      }),
    ),
    getPipelineStatus: vi.fn(() =>
      of({ is_running: false, status: 'idle', started_at: '', logs: [] }),
    ),
    getAutomationStatus: vi.fn(() =>
      of({
        is_active: false,
        is_paused: true,
        is_stopped: false,
        browser_active: false,
        message: 'Paused for review',
      }),
    ),
    getAutomationFunnel: vi.fn(() =>
      of({
        verified_autonomous_submissions: 0,
        jobs_tracked: 2,
        runnable_jobs: 0,
        jobs_queued: 2,
        jobs_with_attempt: 1,
        current_auth_blocked_jobs: 0,
        current_site_changed_jobs: 0,
        historical_auth_blocked_attempts: 0,
        historical_site_changed_attempts: 0,
        total_attempts: 1,
        current_permanent_failures: 1,
        current_retry_wait_jobs: 0,
        current_skipped_jobs: 0,
        generated_artifacts: 2,
        manual_applied: 0,
        applied_artifacts: 0,
        unqueued_artifacts: 0,
        jobs_attempted: 1,
        auth_required: 0,
        site_changed: 0,
        permanent_failures: 1,
        retries: 0,
        unknown: 0,
        jobs_total: 2,
        attempts_total: 1,
        deprecated_fields: [],
        job_states: { failed_retryable: 1, failed_permanent: 1 },
        attempt_outcomes: {},
      }),
    ),
    getAuthStatus: vi.fn(() => of({ profile_dir: '/tmp', platforms: {} })),
    getAuthSession: vi.fn(() =>
      of<AuthSessionStatus>({
        authenticated: true,
        mode: 'local',
        identity: 'local-operator',
        expires_at: null,
        expires_in: null,
        sign_out_url: null,
        reauth_url: '/',
      }),
    ),
    logoutDashboardSession: vi.fn(() =>
      of({ status: 'signed_out', mode: 'local' as const, redirect_url: '/' }),
    ),
    restoreLocalSession: vi.fn(() =>
      of({
        authenticated: true,
        mode: 'local' as const,
        identity: 'local-operator',
        expires_at: null,
        expires_in: null,
        sign_out_url: null,
        reauth_url: '/',
      }),
    ),
    getProfile: vi.fn(() =>
      of({
        full_name: 'Ada Lovelace',
        first_name: 'Ada',
        last_name: 'Lovelace',
        email: 'ada@example.test',
        phone: '',
        city: '',
        country: '',
        address: '',
        postal_code: '',
        linkedin_url: '',
        github_url: '',
        portfolio_url: '',
        languages: '',
        current_company: '',
        current_title: '',
        years_of_experience: '',
        education_institution: '',
        education_degree: '',
        work_authorization: '',
        sponsorship_required: '',
        notice_period: '',
        salary_expectation: { minimum: 60000, desired: 75000, currency: 'EUR', period: 'yearly' },
        willing_to_relocate: false,
        remote_preference: '',
        gender: '',
        veteran_status: '',
        disability_status: '',
      }),
    ),
    updateProfile: vi.fn(() => of({ status: 'saved' })),
    getPublicCvPreview: vi.fn(() =>
      of({ status: 'unavailable' as const, preview: null, error: null }),
    ),
    cancelJob: vi.fn(() => of({ status: 'ok', cancelled: true, message: 'Cancelled' })),
    applyForJob: vi.fn(() => of({ status: 'ok' })),
    batchRequeue: vi.fn(() => of({ count: 1 })),
    batchApply: vi.fn(() => of({ status: 'queued', queued_count: 2 })),
    updateCoverLetter: vi.fn(() => of({ status: 'success', message: 'Saved' })),
    regenerateCv: vi.fn(() =>
      of({
        status: 'success',
        cv_filename: 'CV.pdf',
        cv_pdf_url: '',
        cover_letter: '',
        message: '',
      }),
    ),
    getNotifications: vi.fn(() =>
      of({ status: 'ok', notifications: [], unread_count: 0, total: 0, latest_id: 0 }),
    ),
    getTakeoverStatus: vi.fn(() =>
      of({
        status: 'ok',
        is_takeover_active: false,
        owner: null,
        expires_at: null,
        is_current_owner: false,
        is_paused: false,
        is_stopped: false,
        read_only: true,
      }),
    ),
    updateTrackerStatus: vi.fn(() => of({ status: 'success' })),
  };
}

function makeNotifMock(isPaused = false) {
  return {
    notifications: signal([]),
    unreadCount: signal(0),
    streamConnected: signal(true),
    isPaused: signal(isPaused),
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
  };
}

describe('Signed-in E2E audit regression suite', () => {
  let api: ReturnType<typeof makeApiMock>;
  let notif: ReturnType<typeof makeNotifMock>;

  beforeEach(() => {
    localStorage.clear();
    api = makeApiMock();
    notif = makeNotifMock(false);
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1280 });
    TestBed.configureTestingModule({
      imports: [App],
      providers: [
        provideRouter(routes),
        { provide: ApiService, useValue: api },
        { provide: NotificationService, useValue: notif },
      ],
    });
  });

  afterEach(() => {
    TestBed.inject(DashboardStateService).destroy();
    TestBed.inject(AuthSessionService).destroy();
    localStorage.clear();
    vi.restoreAllMocks();
  });

  it('renders plain URL not found, hides Queue on applied rows, and persists notes in Review modal', async () => {
    const state = TestBed.inject(DashboardStateService);
    const fixture = TestBed.createComponent(DashboardOverlaysComponent);
    state.openReviewModal('app_1');
    fixture.detectChanges();
    await fixture.whenStable();

    const el = fixture.nativeElement as HTMLElement;
    const links = Array.from(el.querySelectorAll('a')).filter((a) =>
      a.textContent?.includes('URL not found'),
    );
    expect(links.length).toBe(0);
    expect(el.textContent).toContain('URL not found');

    const queueBtn = Array.from(el.querySelectorAll('button')).find(
      (b) => b.textContent?.trim() === 'Queue',
    );
    expect(queueBtn).toBeUndefined();

    const notesArea = el.querySelector(
      'textarea[aria-label="Application notes"]',
    ) as HTMLTextAreaElement | null;
    expect(notesArea).toBeTruthy();
    expect(notesArea!.value).toBe('Initial note');
    notesArea!.value = 'Updated note';
    notesArea!.dispatchEvent(new Event('input'));
    fixture.detectChanges();

    const saveNotesBtn = Array.from(el.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('Save Notes'),
    );
    expect(saveNotesBtn).toBeTruthy();
    saveNotesBtn!.click();
    expect(api.updateApplicationNotes).toHaveBeenCalledWith('app_1', 'Updated note');
  });

  it('renders all 5 backend job states without blank select, formats timestamps, and counts failed_retryable + failed_permanent', async () => {
    const state = TestBed.inject(DashboardStateService);
    state.init();
    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();
    await fixture.whenStable();

    const selects = Array.from(
      fixture.nativeElement.querySelectorAll('select[aria-label="Update application status"]'),
    ) as HTMLSelectElement[];
    expect(selects.length).toBe(5);
    expect(new Set(selects.map((s) => s.value))).toEqual(
      new Set(['failed_retryable', 'failed_permanent', 'ready', 'manual', 'unknown_question']),
    );

    const tbodyText =
      (fixture.nativeElement.querySelector('tbody') as HTMLElement).textContent ?? '';
    expect(tbodyText).not.toContain('2026-12-30T10:15:00.123456Z');
    expect(tbodyText).not.toContain('2026-12-30T12:10:00Z');
    const firstDateCell = fixture.nativeElement.querySelector(
      'tbody tr td:nth-child(2)',
    ) as HTMLElement;
    expect(firstDateCell.textContent?.trim().length).toBeGreaterThan(0);

    expect(fixture.componentInstance.rangeStats().failed).toBe(2);
  });

  it('rejects minimum salary greater than desired in ProfileComponent', async () => {
    const fixture = TestBed.createComponent(ProfileComponent);
    const comp = fixture.componentInstance;
    fixture.detectChanges();
    await fixture.whenStable();

    comp.patchSalaryNumber('minimum', 100000);
    comp.patchSalaryNumber('desired', 80000);
    fixture.detectChanges();

    expect(comp.canSave()).toBe(false);
    expect(fixture.nativeElement.textContent?.toLowerCase()).toContain('minimum');
    comp.onSave();
    expect(api.updateProfile).not.toHaveBeenCalled();

    comp.patchSalaryNumber('desired', 120000);
    fixture.detectChanges();
    expect(comp.canSave()).toBe(true);
  });

  it('persists local-mode sign out across service re-instantiation until reauthenticate', () => {
    const auth = TestBed.inject(AuthSessionService);
    auth.refreshSession(false);
    auth.signOut();
    expect(auth.sessionState()).toBe('signed_out');

    // Simulate hard page reload by rebuilding injector with persisted localStorage.
    TestBed.resetTestingModule();
    api = makeApiMock();
    notif = makeNotifMock(false);
    TestBed.configureTestingModule({
      providers: [
        provideRouter(routes),
        { provide: ApiService, useValue: api },
        { provide: NotificationService, useValue: notif },
      ],
    });
    const reloadedAuth = TestBed.inject(AuthSessionService);
    const reloadedState = TestBed.inject(DashboardStateService);
    expect(reloadedAuth.sessionState()).toBe('checking');
    reloadedState.init();
    expect(api.getAuthSession).toHaveBeenCalledTimes(1);
    expect(reloadedAuth.sessionState()).toBe('signed_out');
    expect(api.getApplications).not.toHaveBeenCalled();

    reloadedAuth.reauthenticate('/overview');
    expect(api.restoreLocalSession).toHaveBeenCalledTimes(1);
    expect(reloadedAuth.sessionState()).toBe('active');
  });

  it('clears persisted local sign-out when server switches to Cloudflare Access', () => {
    const auth = TestBed.inject(AuthSessionService);
    auth.refreshSession(false);
    auth.signOut();
    expect(localStorage.getItem('job_applier_local_signed_out')).toBe('1');

    // Authenticated Cloudflare Access session activates and loads data without getting stuck.
    TestBed.resetTestingModule();
    api = makeApiMock();
    api.getAuthSession.mockReturnValue(
      of({
        authenticated: true,
        mode: 'cloudflare_access' as const,
        identity: 'op@example.test',
        expires_at: 9_999_999_999,
        expires_in: 300,
        sign_out_url: '/cdn-cgi/access/logout',
        reauth_url: '/',
      }),
    );
    notif = makeNotifMock(false);
    TestBed.configureTestingModule({
      providers: [
        provideRouter(routes),
        { provide: ApiService, useValue: api },
        { provide: NotificationService, useValue: notif },
      ],
    });
    const cfAuth = TestBed.inject(AuthSessionService);
    const cfState = TestBed.inject(DashboardStateService);
    expect(cfAuth.sessionState()).toBe('checking');
    cfState.init();
    expect(cfAuth.sessionState()).toBe('active');
    expect(localStorage.getItem('job_applier_local_signed_out')).toBeNull();
    expect(api.getApplications).toHaveBeenCalledTimes(1);
    expect(notif.connectEventStream).toHaveBeenCalledTimes(1);
    cfState.destroy();
    cfAuth.destroy();

    // Unauthenticated Cloudflare Access 401 clears local flag and re-authenticates via navigation.
    localStorage.setItem('job_applier_local_signed_out', '1');
    TestBed.resetTestingModule();
    api = makeApiMock();
    api.getAuthSession.mockReturnValue(
      throwError(() => new HttpErrorResponse({ status: 401, error: { detail: 'Unauthorized' } })),
    );
    notif = makeNotifMock(false);
    TestBed.configureTestingModule({
      providers: [
        provideRouter(routes),
        { provide: ApiService, useValue: api },
        { provide: NotificationService, useValue: notif },
      ],
    });
    const originalLocation = window.location;
    const assignSpy = vi.fn();
    Object.defineProperty(window, 'location', {
      configurable: true,
      value: { ...originalLocation, assign: assignSpy },
    });
    try {
      const expiredAuth = TestBed.inject(AuthSessionService);
      const expiredState = TestBed.inject(DashboardStateService);
      expiredState.init();
      expect(expiredAuth.sessionState()).toBe('expired');
      expect(localStorage.getItem('job_applier_local_signed_out')).toBeNull();
      expect(api.getApplications).not.toHaveBeenCalled();
      expiredAuth.reauthenticate('/overview');
      expect(api.restoreLocalSession).not.toHaveBeenCalled();
      expect(assignSpy).toHaveBeenCalledWith('/overview');

      // Open tab already signed out locally navigates to Access when local login returns 401.
      assignSpy.mockClear();
      api.getAuthSession.mockReturnValue(
        of<AuthSessionStatus>({
          authenticated: false,
          mode: 'local',
          identity: null,
          expires_at: null,
          expires_in: null,
          sign_out_url: null,
          reauth_url: '/',
        }),
      );
      expiredAuth.refreshSession(false);
      expect(expiredAuth.sessionState()).toBe('signed_out');
      api.restoreLocalSession.mockReturnValueOnce(
        throwError(
          () =>
            new HttpErrorResponse({
              status: 401,
              error: { detail: 'Missing Cloudflare Access JWT' },
            }),
        ),
      );
      expiredAuth.reauthenticate('/metrics');
      expect(localStorage.getItem('job_applier_local_signed_out')).toBeNull();
      expect(assignSpy).toHaveBeenCalledWith('/metrics');
      expiredAuth.reauthenticate('/metrics');
      expect(api.restoreLocalSession).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(window, 'location', { configurable: true, value: originalLocation });
    }
  });

  it('refreshes cached state_revision on Save Notes before immediate Mark Done', () => {
    const state = TestBed.inject(DashboardStateService);
    state.applications.set([
      {
        id: 'app_1',
        company: 'Acme',
        title: 'Engineer',
        job_url: 'https://example.test/1',
        cv_filename: 'CV.pdf',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-12-30 10:00:00',
        status: 'pending',
        submission_type: 'manual',
        job_state: null,
        state_revision: 1,
      },
    ]);
    state.trackerRecords.set([
      {
        id: 'app_1',
        timestamp: '2026-12-30 10:00:00',
        company: 'Acme',
        title: 'Engineer',
        job_url: 'https://example.test/1',
        platform: 'Greenhouse',
        status: 'pending',
        submission_type: 'manual',
        state_revision: 1,
      },
    ]);
    state.openReviewModal('app_1');
    state.notesDraft.set('Spoke with hiring manager');
    state.saveNotes();

    expect(state.applications()[0].state_revision).toBe(2);
    expect(state.trackerRecords()[0].state_revision).toBe(2);
    state.markDone(state.applications()[0]);
    expect(api.markDone).toHaveBeenCalledWith('app_1', {
      expected_status: 'pending',
      expected_job_state: undefined,
      expected_revision: 2,
    });
  });

  it('counts distinct failed applications for Metrics failure rate with 1 app and 2 failed jobs', () => {
    api.getStats.mockReturnValue(
      of({
        pending: 0,
        applied_folders: 0,
        tracker: {
          total_records: 1,
          applied: 0,
          auto_filled: 0,
          skipped: 0,
          failed: 1,
          platforms: {},
        },
        pipeline: { is_running: false, status: 'idle' },
        queue: { active_jobs: 0, ready: 0 },
      }),
    );
    api.getApplications.mockReturnValue(
      of({
        items: [],
        total: 1,
        version: 'v1',
        counts: {
          all: 1,
          queued: 0,
          action_required: 0,
          pending: 0,
          applied: 0,
          skipped: 0,
          failed: 1,
        },
      }),
    );
    api.getTracker.mockReturnValue(
      of({
        records: [
          {
            id: 'r1',
            timestamp: '2026-12-30T10:15:00Z',
            company: 'A',
            title: 'T',
            job_url: 'https://example.test/1',
            platform: 'greenhouse',
            status: 'failed_retryable',
            submission_type: 'manual',
          },
        ],
        total: 1,
        version: 't1',
      }),
    );
    const state = TestBed.inject(DashboardStateService);
    state.init();
    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();

    expect(fixture.componentInstance.rangeStats().failed).toBe(1);
    expect(fixture.componentInstance.rangeStats().failRate).toBe(100);
    const text = (fixture.nativeElement as HTMLElement).textContent?.replace(/\s+/g, ' ') ?? '';
    expect(text).toContain('1 retryable, 1 permanent jobs');
  });

  it('hides unsupported actions on folder-only records and manual apps without a job', () => {
    const state = TestBed.inject(DashboardStateService);
    state.applications.set([
      {
        id: 'folder:pending:shared_app',
        company: 'Folder Co',
        title: 'SRE',
        job_url: 'https://example.test/folder',
        cv_filename: 'CV.pdf',
        has_cover_letter: true,
        cover_letter_preview: 'Hi',
        pdf_url: '',
        created_at: '2026-12-30 10:00:00',
        status: 'pending',
        submission_type: 'folder_only',
        folder_name: 'shared_app',
        job_id: null,
        job_state: null,
      },
      {
        id: 'manual_no_job',
        company: 'Manual Co',
        title: 'Platform',
        job_url: 'https://example.test/manual',
        cv_filename: '',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-12-30 10:00:00',
        status: 'manual',
        submission_type: 'manual',
        job_id: null,
        job_state: null,
      },
      {
        id: 'uq_with_job',
        company: 'Question Co',
        title: 'Backend',
        job_url: 'https://example.test/uq',
        cv_filename: '',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-12-30 10:00:00',
        status: 'pending',
        submission_type: 'manual',
        job_id: 'job_9',
        job_state: 'unknown_question',
      },
    ]);

    const overview = TestBed.createComponent(OverviewComponent);
    overview.detectChanges();
    const cards = Array.from(overview.nativeElement.querySelectorAll('article')) as HTMLElement[];
    expect(cards.length).toBe(3);

    const buttonLabels = (card: HTMLElement) =>
      Array.from(card.querySelectorAll('button')).map(
        (b) => b.textContent?.trim() || b.getAttribute('aria-label') || '',
      );

    const folderButtons = buttonLabels(cards[0]);
    expect(folderButtons).toContain('Review');
    expect(folderButtons).not.toContain('Queue');
    expect(folderButtons).not.toContain('Mark applied');
    expect(folderButtons).not.toContain('Remove application');
    expect((cards[0].querySelector('input[type="checkbox"]') as HTMLInputElement).disabled).toBe(
      true,
    );

    const manualButtons = buttonLabels(cards[1]);
    expect(manualButtons).not.toContain('Resolve');
    expect(manualButtons).not.toContain('Takeover');
    expect(manualButtons).not.toContain('Skip');

    const uqButtons = buttonLabels(cards[2]);
    expect(uqButtons).toContain('Resolve');
    expect(uqButtons).toContain('Takeover');
    expect(uqButtons).toContain('Skip');

    // Select All and batchApply exclude folder-only records on mixed pages.
    state.selectAllApplications();
    expect(state.selectedAppIds()).toEqual(new Set(['manual_no_job', 'uq_with_job']));
    state.selectedAppIds.set(
      new Set(['folder:pending:shared_app', 'manual_no_job', 'uq_with_job']),
    );
    state.batchApply(5, 'assisted');
    expect(api.batchApply).toHaveBeenCalledWith(5, 'assisted', ['manual_no_job', 'uq_with_job']);

    api.getApplication.mockReturnValueOnce(
      of({
        id: 'folder:pending:shared_app',
        company: 'Folder Co',
        title: 'SRE',
        job_url: 'https://example.test/folder',
        cv_filename: 'CV.pdf',
        cv_pdf_url: '/files/applications/shared_app/CV.pdf',
        cover_letter: 'Hello',
        tailored_resume: {},
        bookmarklet: '',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
        notes: '',
        status: 'pending',
        platform: 'Generic',
        submission_type: 'folder_only',
      }),
    );
    const overlays = TestBed.createComponent(DashboardOverlaysComponent);
    state.openReviewModal('folder:pending:shared_app');
    overlays.detectChanges();
    const modalButtons = Array.from(
      overlays.nativeElement.querySelectorAll('button'),
    ) as HTMLButtonElement[];
    expect(modalButtons.find((b) => b.textContent?.trim() === 'Queue')).toBeUndefined();
    expect(modalButtons.find((b) => b.textContent?.includes('Save Notes'))?.disabled).toBe(true);
    expect(modalButtons.find((b) => b.textContent?.includes('Save Letter'))?.disabled).toBe(true);
    expect(modalButtons.find((b) => b.textContent?.includes('Regenerate CV'))?.disabled).toBe(true);
  });

  it('selects one duplicate URL row and queues its exact application ID', () => {
    const state = TestBed.inject(DashboardStateService);
    const fixture = TestBed.createComponent(MetricsComponent);
    const row = {
      job_url: 'https://example.test/jobs/one',
      status: 'pending',
      company: 'A',
      title: 'Engineer',
      timestamp: new Date().toISOString(),
      platform: 'Greenhouse',
      submission_type: 'manual',
    };
    fixture.detectChanges();
    state.trackerRecords.set([
      { ...row, id: 'one' },
      { ...row, id: 'two' },
    ]);
    fixture.detectChanges();
    const [first, second] = Array.from(
      fixture.nativeElement.querySelectorAll('tbody input[type="checkbox"]'),
    ) as HTMLInputElement[];
    first.click();
    fixture.detectChanges();
    expect(second.checked).toBe(false);
    state.sendSelectedTrackerToQueue();
    expect(api.batchRequeue).toHaveBeenCalledWith({
      items: [expect.objectContaining({ app_id: 'one' })],
    });
  });

  it('counts a job-only failure inside the selected time range', () => {
    const state = TestBed.inject(DashboardStateService);
    const fixture = TestBed.createComponent(MetricsComponent);
    const row = {
      job_url: 'https://example.test/jobs/one',
      status: 'pending',
      company: 'A',
      title: 'Engineer',
      timestamp: new Date().toISOString(),
      platform: 'Greenhouse',
      submission_type: 'manual',
    };
    state.trackerRecords.set([
      {
        ...row,
        timestamp: new Date().toISOString(),
        status: 'pending',
        failed: true,
      },
    ]);
    fixture.componentInstance.setTimeRange('24h');
    expect(fixture.componentInstance.rangeStats().failed).toBe(1);
  });

  it('excludes applied rows from Batch Queue selection and submission', () => {
    const state = TestBed.inject(DashboardStateService);
    const row = { id: 'one', status: 'pending' } as ReturnType<typeof state.applications>[number];
    state.applications.set([row, { ...row, id: 'done', status: 'applied' }]);
    state.selectAllApplications();
    expect([...state.selectedAppIds()]).toEqual(['one']);
    state.selectedAppIds.set(new Set(['one', 'done']));
    state.batchApply();
    expect(api.batchApply).toHaveBeenCalledWith(5, 'assisted', ['one']);
  });

  it('updates only the targeted duplicate-URL tracker row and disables folder-only status', async () => {
    const tracker = {
      records: [
        {
          id: 'dup_1',
          timestamp: '2026-12-30T12:00:00Z',
          company: 'A',
          title: 'One',
          job_url: 'https://example.test/dup',
          platform: 'greenhouse',
          status: 'pending',
          submission_type: 'manual',
        },
        {
          id: 'dup_2',
          timestamp: '2026-12-30T11:00:00Z',
          company: 'A',
          title: 'Two',
          job_url: 'https://example.test/dup',
          platform: 'greenhouse',
          status: 'pending',
          submission_type: 'manual',
        },
        {
          id: '',
          timestamp: '2026-12-30T10:00:00Z',
          company: 'Folder',
          title: 'Three',
          job_url: 'https://example.test/folder-applied',
          platform: 'Generic',
          status: 'applied',
          submission_type: 'folder_applied',
        },
      ],
      total: 3,
      version: 't2',
    };
    api.getTracker.mockReturnValue(of(tracker));
    const state = TestBed.inject(DashboardStateService);
    const fixture = TestBed.createComponent(MetricsComponent);
    fixture.detectChanges();
    await fixture.whenStable();

    const selects = Array.from(
      fixture.nativeElement.querySelectorAll('select[aria-label="Update application status"]'),
    ) as HTMLSelectElement[];
    expect(selects.map((s) => s.disabled)).toEqual([false, false, true]);
    const countReads = api.getStats.mock.calls.length;
    api.getTracker.mockReturnValue(
      of({
        ...tracker,
        version: 't3',
        records: tracker.records.map((r) =>
          r.id === 'dup_1' ? { ...r, status: 'failed_permanent', state_revision: 2 } : r,
        ),
      }),
    );
    selects[0].value = 'failed_permanent';
    selects[0].dispatchEvent(new Event('change'));
    fixture.detectChanges();
    expect(api.updateTrackerStatus).toHaveBeenCalledWith(
      'https://example.test/dup',
      'failed_permanent',
      '',
      'dup_1',
    );
    expect(state.trackerRecords().find((r) => r.id === 'dup_1')?.status).toBe('failed_permanent');
    expect(state.trackerRecords().find((r) => r.id === 'dup_2')?.status).toBe('pending');
    expect(state.trackerRecords().find((r) => r.id === 'dup_1')?.state_revision).toBe(2);
    expect(api.getStats.mock.calls.length).toBeGreaterThan(countReads);
  });

  it('enforces sidebar aria-current, main tabindex, mobile nav aria/inert, sign-out aria-label, banner spacing/dedup, and cancel job modal', async () => {
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 390 });
    notif.isPaused.set(true);
    const router = TestBed.inject(Router);
    const fixture = TestBed.createComponent(App);
    fixture.detectChanges();

    for (const route of [
      '/overview',
      '/scraping',
      '/live-view',
      '/console',
      '/metrics',
      '/profile',
      '/accounts',
    ]) {
      await router.navigateByUrl(route);
      fixture.detectChanges();
      const activeLinks = Array.from(
        fixture.nativeElement.querySelectorAll('aside nav a[aria-current="page"]'),
      ) as HTMLAnchorElement[];
      expect(activeLinks.length).toBe(1);
      expect(activeLinks[0].getAttribute('href')).toBe(route);
    }

    const main = fixture.nativeElement.querySelector('main#main-content') as HTMLElement;
    expect(main.getAttribute('tabindex')).toBe('-1');

    const menuBtn = fixture.nativeElement.querySelector(
      'button[aria-label="Open navigation menu"]',
    ) as HTMLButtonElement;
    const aside = fixture.nativeElement.querySelector(
      'aside[aria-label="Primary navigation"]',
    ) as HTMLElement;
    expect(menuBtn.getAttribute('aria-expanded')).toBe('false');
    expect(aside.getAttribute('aria-hidden')).toBe('true');
    expect(aside.hasAttribute('inert')).toBe(true);

    menuBtn.click();
    fixture.detectChanges();
    expect(menuBtn.getAttribute('aria-expanded')).toBe('true');
    expect(aside.getAttribute('aria-hidden')).toBeNull();
    expect(aside.hasAttribute('inert')).toBe(false);
    (aside.querySelector('a') as HTMLAnchorElement).focus();
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    fixture.detectChanges();
    expect(menuBtn.getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe(menuBtn);

    const signOutBtn = fixture.nativeElement.querySelector(
      'button[title="Sign out of dashboard session"]',
    ) as HTMLButtonElement;
    expect(signOutBtn.getAttribute('aria-label')).toBeTruthy();

    // Paused banner hides Live View link on /live-view and avoids touching h1 via mb-5.
    await router.navigateByUrl('/live-view');
    fixture.detectChanges();
    const alertBanner = Array.from(
      fixture.nativeElement.querySelectorAll('main > div[role="alert"]'),
    ).find((d) => (d as HTMLElement).textContent?.includes('Automation Paused')) as HTMLElement;
    expect(alertBanner).toBeTruthy();
    expect(alertBanner.className).toContain('mb-5');
    const liveViewInBanner = Array.from(alertBanner.querySelectorAll('a')).find(
      (a) => a.getAttribute('href') === '/live-view',
    );
    expect(liveViewInBanner).toBeUndefined();

    // Paused banner hides Resolve/Skip for an idle worker's last failed job and shows them for a valid active job.
    const state = TestBed.inject(DashboardStateService);
    const bannerButtons = () =>
      Array.from(alertBanner.querySelectorAll('button')).map((b) => b.textContent?.trim());
    state.automationStatus.set({
      is_active: false,
      is_paused: true,
      app_id: 'failed_app',
      step: 'failed',
    });
    fixture.detectChanges();
    expect(bannerButtons()).not.toContain('Resolve');
    expect(bannerButtons()).not.toContain('Skip');
    state.automationStatus.set({
      is_active: true,
      is_paused: true,
      active_job: { id: 'job_7', state: 'unknown_question', is_cancelled: 0 },
    });
    fixture.detectChanges();
    expect(bannerButtons()).toContain('Resolve');
    expect(bannerButtons()).toContain('Skip');

    // Overview removes duplicate paused/action-required status bar when global banner is shown.
    await router.navigateByUrl('/overview');
    fixture.detectChanges();
    await fixture.whenStable();
    const resumeButtons = Array.from(fixture.nativeElement.querySelectorAll('button')).filter(
      (b) => (b as HTMLElement).textContent?.trim() === 'Resume',
    );
    expect(resumeButtons.length).toBe(1);

    // Cancel queued job uses accessible in-app confirmation modal, not window.confirm.
    const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(true);
    state.cancelJob('job_42');
    fixture.detectChanges();
    expect(confirmSpy).not.toHaveBeenCalled();
    expect(api.cancelJob).not.toHaveBeenCalled();
    const dialog = fixture.nativeElement.querySelector(
      '[role="alertdialog"]',
    ) as HTMLElement | null;
    expect(dialog).toBeTruthy();
    expect(dialog!.textContent).toContain('job_42');
    const confirmBtn = Array.from(dialog!.querySelectorAll('button')).find((b) =>
      b.textContent?.includes('Cancel Job'),
    ) as HTMLButtonElement;
    confirmBtn.click();
    fixture.detectChanges();
    expect(api.cancelJob).toHaveBeenCalledWith('job_42');
  });
});
