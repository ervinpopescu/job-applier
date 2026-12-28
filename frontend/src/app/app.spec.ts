import { describe, it, expect, beforeEach, vi, afterEach } from 'vitest';
import { ComponentFixture, TestBed } from '@angular/core/testing';
import { of, Subject, throwError } from 'rxjs';
import { App } from './app';
import { ApiService } from './services/api.service';
import { classifyHttpError, type TakeoverStatus } from './models/types';
import { VncClientService, type RfbLike } from './services/vnc-client.service';

describe('Error Classification - classifyHttpError', () => {
  it('classifies status 0 as network outage', () => {
    const err = {
      status: 0,
      message: 'Http failure response for http://localhost: 0 Unknown Error',
    };
    const classified = classifyHttpError(err);
    expect(classified.category).toBe('network');
    expect(classified.status).toBe(0);
    expect(classified.title).toBe('Backend Unreachable');
    expect(classified.message).toContain('Cannot connect to the server');
  });

  it('classifies status 401/403 as auth denied', () => {
    const err = { status: 403, error: { detail: 'Forbidden proxy access' } };
    const classified = classifyHttpError(err);
    expect(classified.category).toBe('auth');
    expect(classified.status).toBe(403);
    expect(classified.title).toBe('Access Denied');
    expect(classified.message).toBe('Forbidden proxy access');
  });

  it('classifies status 404 as routing error', () => {
    const err = { status: 404, error: { detail: 'Not Found' } };
    const classified = classifyHttpError(err);
    expect(classified.category).toBe('routing');
    expect(classified.status).toBe(404);
    expect(classified.title).toBe('Endpoint Not Found (404)');
  });

  it('classifies status 500+ as server error', () => {
    const err = { status: 502, error: { detail: 'Bad Gateway' } };
    const classified = classifyHttpError(err);
    expect(classified.category).toBe('server');
    expect(classified.status).toBe(502);
    expect(classified.title).toBe('Server Error (502)');
  });

  it('sanitizes raw HTML, doctype, or tracebacks from error detail case-insensitively', () => {
    const htmlErr = {
      status: 500,
      error: {
        detail: '<!DOCTYPE HTML><html><body>TRACEBACK (most recent call): crash</body></html>',
      },
    };
    const classified = classifyHttpError(htmlErr);
    expect(classified.message).not.toContain('<html');
    expect(classified.message).not.toContain('TRACEBACK');
    expect(classified.message).toBe(
      'An internal server error occurred on the backend. Check service logs.',
    );
  });
});

describe('App Component - State & Degraded Mode Recovery', () => {
  let app: App;
  let fixture: ComponentFixture<App>;
  let mockApi: Partial<ApiService>;
  let mockRfb: RfbLike;
  let mockVncFactory: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'EventSource',
      class {
        addEventListener(): void {}
        close(): void {}
      },
    );

    mockVncFactory = vi.fn(() => mockRfb);
    mockRfb = {
      viewOnly: true,
      clipViewport: false,
      dragViewport: false,
      scaleViewport: false,
      resizeSession: false,
      focusOnClick: true,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      disconnect: vi.fn(),
      focus: vi.fn(),
      sendKey: vi.fn(),
      clipboardPasteFrom: vi.fn(),
    };

    mockApi = {
      getStats: vi
        .fn()
        .mockReturnValue(of({ pending: 10, applied_folders: 2, tracker: { total_records: 5 } })),
      getApplications: vi
        .fn()
        .mockReturnValue(
          of({ items: [{ id: 'app1', company: 'Acme', title: 'DevOps' }], total: 1 }),
        ),
      getTracker: vi.fn().mockReturnValue(
        of({
          records: [{ timestamp: '2026-09-05', company: 'Acme', status: 'applied' }],
          total: 1,
        }),
      ),
      getProfile: vi
        .fn()
        .mockReturnValue(of({ full_name: 'Alex Example', email: 'alex@example.com' })),
      getAuthStatus: vi
        .fn()
        .mockReturnValue(of({ profile_dir: '.browser_profile', platforms: {} })),
      getPipelineStatus: vi
        .fn()
        .mockReturnValue(of({ is_running: false, status: 'idle', logs: [] })),
      getAutomationStatus: vi.fn().mockReturnValue(of({ is_active: false })),
      getTakeoverStatus: vi.fn().mockReturnValue(of({ is_takeover_active: false })),
      getVncCredentials: vi.fn().mockReturnValue(of({ password: 'testpass' })),
      claimTakeover: vi.fn().mockReturnValue(of({ success: true, lease_seconds: 300 })),
      renewTakeover: vi.fn().mockReturnValue(
        of({
          status: 'success',
          owner: 'operator',
          expires_at: new Date(Date.now() + 300_000).toISOString(),
          lease_seconds: 300,
        }),
      ),
      releaseTakeover: vi.fn().mockReturnValue(of({ success: true })),
      resumeTakeover: vi.fn().mockReturnValue(of({ success: true, message: 'Resumed' })),
      reopenAuthSession: vi.fn().mockReturnValue(of({ success: true, message: 'Reopened' })),
      importBackup: vi.fn(),
      resolveUrl: vi.fn().mockImplementation((path: string) => path),
      getExportUrl: vi.fn().mockReturnValue('/api/export'),
      getTrackerExportCsvUrl: vi.fn().mockReturnValue('/api/tracker/export'),
    };

    TestBed.configureTestingModule({
      imports: [App],
      providers: [
        { provide: ApiService, useValue: mockApi },
        { provide: VncClientService, useValue: { create: mockVncFactory } },
      ],
    });

    fixture = TestBed.createComponent(App);
    app = fixture.componentInstance;
  });

  afterEach(() => {
    app.ngOnDestroy();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('keeps every primary navigation destination visible without a scrolling strip', () => {
    fixture.detectChanges();

    const nav = fixture.nativeElement.querySelector('.primary-nav') as HTMLElement;
    const tabs = Array.from(nav.querySelectorAll('button')) as HTMLButtonElement[];

    expect(tabs).toHaveLength(5);
    expect(nav.className).not.toContain('overflow-x-auto');
    expect(tabs.every((tab) => tab.className.includes('flex-1'))).toBe(true);
    expect(tabs.map((tab) => tab.getAttribute('aria-label'))).toEqual([
      'Applications dashboard',
      'Automation metrics',
      'Scraper configuration',
      'Execution console',
      'Candidate profile',
    ]);
  });

  it('opens the safe main resume viewer from the More actions menu', () => {
    mockApi.getMainResume = vi.fn().mockReturnValue(
      of({
        status: 'ready',
        resume: {
          contact: { name: 'Synthetic Candidate', email: 'candidate@example.test' },
          summary: 'Synthetic summary',
          experience: [],
          skills: ['Python'],
          education: {},
          projects: [
            { name: 'Example', description: 'Example project', url: 'https://example.test' },
          ],
        },
        artifact_url: '/api/resume/main.pdf',
        generation_id: null,
        updated_at: null,
        error: null,
        retry_after_seconds: null,
      }),
    );

    app.openResumeViewer();
    fixture.detectChanges();

    expect(
      fixture.nativeElement.querySelector('[aria-labelledby="resume-viewer-title"]'),
    ).not.toBeNull();
    expect(fixture.nativeElement.textContent).toContain('Synthetic Candidate');
    expect(fixture.nativeElement.textContent).toContain('Example project');
  });

  it('provides distinct, non-duplicated controls for viewing structured resume, previewing PDF, and downloading artifact', () => {
    mockApi.getMainResume = vi.fn().mockReturnValue(
      of({
        status: 'ready',
        resume: {
          contact: { name: 'Synthetic Candidate', email: 'candidate@example.test' },
          summary: 'Synthetic summary',
          experience: [],
          skills: ['Python'],
          education: {},
          projects: [
            { name: 'Example', description: 'Example project', url: 'https://example.test' },
          ],
        },
        artifact_url: '/api/resume/main.pdf',
        download_url: '/api/resume/main.pdf?download=true',
        generation_id: null,
        updated_at: null,
        error: null,
        retry_after_seconds: null,
      }),
    );

    app.openResumeViewer();
    fixture.detectChanges();

    // 1. In structured view: mode tabs and exactly one download action in the header
    const tablist = fixture.nativeElement.querySelector(
      'div[role="tablist"][aria-label="Resume view modes"]',
    ) as HTMLElement;
    expect(tablist).not.toBeNull();

    const tabs = Array.from(tablist.querySelectorAll('button[role="tab"]')) as HTMLButtonElement[];
    expect(tabs.length).toBe(2);
    const [structuredTab, previewTab] = tabs;

    expect(structuredTab.textContent?.trim()).toContain('Structured');
    expect(structuredTab.getAttribute('aria-selected')).toBe('true');
    expect(previewTab.textContent?.trim()).toContain('PDF Preview');
    expect(previewTab.getAttribute('aria-selected')).toBe('false');

    // Exactly one persistent Download PDF link exists in the viewer (in header)
    const downloadLinks = fixture.nativeElement.querySelectorAll(
      'a[aria-label="Download main resume PDF"]',
    );
    expect(downloadLinks.length).toBe(1);
    const downloadLink = downloadLinks[0] as HTMLAnchorElement;
    expect(downloadLink.getAttribute('download')).toBe('main-resume.pdf');
    expect(downloadLink.getAttribute('href')).toContain('/api/resume/main.pdf?download=true');

    // Structured resume content is visible
    expect(fixture.nativeElement.textContent).toContain('Synthetic Candidate');

    // Verify duplicate controls are absent: no duplicate Open PDF button
    expect(
      fixture.nativeElement.querySelector('button[aria-label="Open PDF inline preview"]'),
    ).toBeNull();

    // 2. Switch to PDF preview via the mode switcher tab
    previewTab.click();
    fixture.detectChanges();

    expect(structuredTab.getAttribute('aria-selected')).toBe('false');
    expect(previewTab.getAttribute('aria-selected')).toBe('true');

    // PDF preview iframe is displayed
    const iframe = fixture.nativeElement.querySelector(
      'iframe[title="Main resume PDF inline preview"]',
    ) as HTMLIFrameElement;
    expect(iframe).not.toBeNull();
    expect(iframe.getAttribute('src')).toContain('/api/resume/main.pdf');

    // In preview mode: Open in new tab is available
    const openInNewTabLink = fixture.nativeElement.querySelector(
      'a[aria-label="Open PDF preview in new tab"]',
    ) as HTMLAnchorElement;
    expect(openInNewTabLink).not.toBeNull();
    expect(openInNewTabLink.getAttribute('href')).toContain('/api/resume/main.pdf');
    expect(openInNewTabLink.getAttribute('target')).toBe('_blank');

    // Verify duplicate controls are absent in preview mode:
    // No duplicate Back to structured view button (switching is owned by the header tablist)
    expect(
      fixture.nativeElement.querySelector('button[aria-label="Back to structured resume view"]'),
    ).toBeNull();
    // No duplicate Download PDF link in preview toolbar (still exactly one in header)
    expect(
      fixture.nativeElement.querySelectorAll('a[aria-label="Download main resume PDF"]').length,
    ).toBe(1);

    // 3. Switch back to structured view via the mode switcher tab
    structuredTab.click();
    fixture.detectChanges();

    expect(structuredTab.getAttribute('aria-selected')).toBe('true');
    expect(previewTab.getAttribute('aria-selected')).toBe('false');
    expect(
      fixture.nativeElement.querySelector('iframe[title="Main resume PDF inline preview"]'),
    ).toBeNull();
    expect(fixture.nativeElement.textContent).toContain('Synthetic Candidate');

    // 4. Close the viewer via the dedicated close button
    const closeBtn = fixture.nativeElement.querySelector(
      'button[aria-label="Close main resume viewer"]',
    ) as HTMLButtonElement;
    expect(closeBtn).not.toBeNull();
    closeBtn.click();
    fixture.detectChanges();

    expect(
      fixture.nativeElement.querySelector('[aria-labelledby="resume-viewer-title"]'),
    ).toBeNull();
  });

  it('renders resume viewer buttons with matching Lucide file-text icon, accessible labeling, and correct spacing', async () => {
    await app.loadInitialData();
    fixture.detectChanges();

    // Primary Review CV viewer button in queue card actions
    const reviewBtn = fixture.nativeElement.querySelector(
      'button[aria-label="Review tailored CV"]',
    ) as HTMLButtonElement;
    expect(reviewBtn).not.toBeNull();
    expect(reviewBtn.getAttribute('title')).toBe('Review tailored CV');
    expect(reviewBtn.className).toContain('flex');
    expect(reviewBtn.className).toContain('items-center');
    expect(reviewBtn.className).toContain('gap-1');

    const reviewIcon = reviewBtn.querySelector('app-icon');
    expect(reviewIcon).not.toBeNull();
    expect(reviewIcon?.getAttribute('name')).toBe('file-text');
    expect(reviewIcon?.querySelector('svg g')).not.toBeNull();

    // Main resume viewer button in more actions menu
    const moreButton = fixture.nativeElement.querySelector(
      '.more-actions-trigger',
    ) as HTMLButtonElement;
    moreButton.click();
    fixture.detectChanges();

    const mainResumeBtn = fixture.nativeElement.querySelector(
      'button[aria-label="View main resume"]',
    ) as HTMLButtonElement;
    expect(mainResumeBtn).not.toBeNull();
    expect(mainResumeBtn.getAttribute('title')).toBe('View the canonical main resume');
    expect(mainResumeBtn.className).toContain('flex');
    expect(mainResumeBtn.className).toContain('items-center');
    expect(mainResumeBtn.className).toContain('gap-2');

    const mainResumeIcon = mainResumeBtn.querySelector('app-icon');
    expect(mainResumeIcon).not.toBeNull();
    expect(mainResumeIcon?.getAttribute('name')).toBe('file-text');
    expect(mainResumeIcon?.querySelector('svg g')).not.toBeNull();
  });

  it('keeps compact actions accessible through the More actions menu', async () => {
    fixture.detectChanges();

    const shell = fixture.nativeElement.querySelector('.app-shell') as HTMLElement;
    const moreButton = fixture.nativeElement.querySelector(
      '.more-actions-trigger',
    ) as HTMLButtonElement;
    const actionButtons = Array.from(
      fixture.nativeElement.querySelectorAll('.header-actions > button'),
    ) as HTMLButtonElement[];

    expect(shell.className).not.toContain('overflow-x-hidden');
    expect(actionButtons.map((button) => button.getAttribute('aria-label'))).toEqual([
      'Manage platform logins and session cookies',
      'Open live browser view and operator takeover controls',
      'Open alerts and notification history',
    ]);
    expect(moreButton.getAttribute('aria-label')).toBe('More actions');
    expect(moreButton.getAttribute('aria-expanded')).toBe('false');
    expect(fixture.nativeElement.querySelector('#more-actions-menu')).toBeNull();

    moreButton.click();
    fixture.detectChanges();

    expect(moreButton.getAttribute('aria-expanded')).toBe('true');
    const menu = fixture.nativeElement.querySelector('#more-actions-menu') as HTMLElement;
    expect(menu.getAttribute('role')).toBe('menu');
    expect(
      Array.from(menu.querySelectorAll('[role="menuitem"]')).map((item) =>
        item.textContent?.trim(),
      ),
    ).toEqual(['Export backup', 'Import backup', 'View main resume']);

    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    fixture.detectChanges();
    await Promise.resolve();
    expect(moreButton.getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe(moreButton);

    moreButton.click();
    fixture.detectChanges();
    document.body.click();
    fixture.detectChanges();
    await Promise.resolve();
    expect(moreButton.getAttribute('aria-expanded')).toBe('false');
  });

  it('distinguishes authentication waiting from a true emergency stop', () => {
    app.automationStatus.set({
      is_active: false,
      step: 'auth_required',
      message: 'Authentication required.',
    });
    app.notifService.isPaused.set(true);
    app.notifService.isStopped.set(false);

    expect(app.isAuthenticationWaiting()).toBe(true);
    expect(app.automationBannerTitle()).toBe('Waiting for Authentication');
    expect(app.automationBannerMessage()).toContain('Open Browser View');

    app.notifService.isStopped.set(true);
    expect(app.automationBannerTitle()).toBe('Automation Stopped (Emergency Stop)');
    expect(app.automationBannerMessage()).toContain('Emergency stop engaged');
  });

  it('renders durable funnel metrics and sanitized per-application history state', () => {
    mockApi.getAutomationFunnel = vi.fn().mockReturnValue(
      of({
        verified_autonomous_submissions: 1,
        jobs_tracked: 4,
        runnable_jobs: 0,
        jobs_queued: 4,
        jobs_with_attempt: 4,
        current_auth_blocked_jobs: 1,
        current_site_changed_jobs: 2,
        historical_auth_blocked_attempts: 1,
        historical_site_changed_attempts: 2,
        total_attempts: 4,
        current_permanent_failures: 0,
        current_retry_wait_jobs: 1,
        current_skipped_jobs: 0,
        generated_artifacts: 7,
        manual_applied: 2,
        applied_artifacts: 2,
        unqueued_artifacts: 3,
        jobs_attempted: 4,
        auth_required: 1,
        site_changed: 2,
        permanent_failures: 0,
        retries: 1,
        unknown: 0,
        jobs_total: 4,
        attempts_total: 4,
        deprecated_fields: ['jobs_attempted', 'auth_required', 'site_changed'],
        job_states: {},
        attempt_outcomes: {},
      }),
    );
    mockApi.getApplicationAutomationStatus = vi.fn().mockReturnValue(
      of({
        app_id: 'app1',
        jobs: [{ job_id: 'job1', app_id: 'app1', state: 'in_progress', step: 'filling' }],
      }),
    );
    mockApi.getApplicationAutomationEvents = vi.fn().mockReturnValue(
      of({
        app_id: 'app1',
        events: [
          {
            id: 1,
            app_id: 'app1',
            event_type: 'filling',
            message: 'Sanitized event',
            created_at: '2026-09-09T12:00:00Z',
          },
        ],
        next_after: 1,
        has_more: false,
      }),
    );

    app.loadAutomationFunnel();
    fixture.detectChanges();
    const funnelText = fixture.nativeElement.textContent as string;
    expect(funnelText).toContain('Jobs tracked');
    expect(funnelText).toContain('Runnable jobs');
    expect(funnelText).toContain('Auth-block attempts (historical)');
    expect(funnelText).toContain('Attempt rows (all)');
    expect(funnelText).not.toContain('Jobs attempted');

    app.toggleAutomationHistory({
      id: 'app1',
      company: 'Acme',
      title: 'DevOps',
      job_url: 'https://example.test',
      cv_filename: '',
      has_cover_letter: false,
      cover_letter_preview: '',
      pdf_url: '',
      created_at: '',
    });

    expect(app.automationFunnel()?.verified_autonomous_submissions).toBe(1);
    expect(app.isAutomationHistoryOpen('app1')).toBe(true);
    expect(app.automationHistory()['app1'].events[0].message).toBe('Sanitized event');
  });

  it('loadInitialData settles isLoading to false only after requests complete', async () => {
    expect(app.isLoading()).toBe(false);

    const promise = app.loadInitialData();
    // While in progress or immediately after forkJoin settlement
    await promise;

    expect(app.isLoading()).toBe(false);
    expect(app.stats()?.pending).toBe(10);
    expect(app.applications().length).toBe(1);
    expect(app.resourceStates().applications.status).toBe('ready');
    expect(app.hasDegradedResources()).toBe(false);
  });

  it('handles partial failure: preserves successful data while marking failed resource as degraded', async () => {
    // Stats succeeds, applications fails with 500
    mockApi.getApplications = vi
      .fn()
      .mockReturnValue(
        throwError(() => ({ status: 500, error: { detail: 'DB connection error' } })),
      );

    await app.loadInitialData();

    expect(app.isLoading()).toBe(false);
    // Successful stats is preserved
    expect(app.stats()?.pending).toBe(10);
    expect(app.resourceStates().stats.status).toBe('ready');

    // Failed applications enters error state
    expect(app.resourceStates().applications.status).toBe('error');
    expect(app.resourceStates().applications.error?.category).toBe('server');

    // Overall degraded mode is triggered
    expect(app.hasDegradedResources()).toBe(true);
    expect(app.degradedResourceNames()).toContain('Queue');
    expect(app.primaryDegradedMessage()).toBe('DB connection error');
  });

  it('preserves cached data when a subsequent refresh fails (stale data preservation)', async () => {
    // Initial successful load
    await app.loadInitialData();
    expect(app.applications().length).toBe(1);

    // Subsequent loadApplications fails with status 0
    mockApi.getApplications = vi.fn().mockReturnValue(throwError(() => ({ status: 0 })));
    app.loadApplications();

    // The applications array retains previously loaded data!
    expect(app.applications().length).toBe(1);
    expect(app.resourceStates().applications.status).toBe('error');
    expect(app.hasDegradedResources()).toBe(true);
  });

  it('retryFailedResources retries degraded items and clears degraded status on recovery', async () => {
    mockApi.getApplications = vi.fn().mockReturnValue(throwError(() => ({ status: 503 })));
    await app.loadInitialData();

    expect(app.hasDegradedResources()).toBe(true);
    expect(app.resourceStates().applications.status).toBe('error');

    // Now backend recovers
    mockApi.getApplications = vi
      .fn()
      .mockReturnValue(of({ items: [{ id: 'app1' }, { id: 'app2' }], total: 2 }));

    await app.retryFailedResources();

    expect(app.resourceStates().applications.status).toBe('ready');
    expect(app.hasDegradedResources()).toBe(false);
    expect(app.applications().length).toBe(2);
    expect(app.retryAttempt()).toBe(1);
  });

  it('advances retry failures from the 5-second delay to the 15-second delay', async () => {
    mockApi.getApplications = vi.fn().mockReturnValue(throwError(() => ({ status: 503 })));
    await app.loadInitialData();

    expect(app.retryCountdown()).toBe(5);
    await app.retryFailedResources();

    expect(app.retryAttempt()).toBe(2);
    expect(app.retryCountdown()).toBe(15);
  });

  it('refreshPoll suppresses error toasts to prevent toast storms on background poll failure', () => {
    mockApi.getPipelineStatus = vi
      .fn()
      .mockReturnValue(
        throwError(() => ({ status: 500, error: { detail: 'Internal Server Error' } })),
      );
    mockApi.getAutomationStatus = vi.fn().mockReturnValue(throwError(() => ({ status: 0 })));

    app.refreshPoll();

    // Error states are captured
    expect(app.resourceStates().pipeline.status).toBe('error');
    expect(app.resourceStates().automation.status).toBe('error');

    // Toast remains not visible: no noisy alerts for background polling!
    expect(app.toast().visible).toBe(false);
  });

  it('does not bypass retry backoff by polling failed statistics', () => {
    app.setResourceStatus('stats', 'error', classifyHttpError({ status: 503 }));
    vi.mocked(mockApi.getStats!).mockClear();

    app.refreshPoll();

    expect(mockApi.getStats).not.toHaveBeenCalled();
  });

  it('retries and recovers failed pipeline polling through the shared backoff', async () => {
    mockApi.getPipelineStatus = vi.fn().mockReturnValue(throwError(() => ({ status: 503 })));
    app.refreshPoll();

    expect(app.resourceStates().pipeline.error?.category).toBe('server');
    expect(app.hasDegradedResources()).toBe(true);

    mockApi.getPipelineStatus = vi
      .fn()
      .mockReturnValue(of({ is_running: false, status: 'idle', started_at: '', logs: [] }));
    await app.retryFailedResources();

    expect(app.resourceStates().pipeline.status).toBe('ready');
    expect(app.resourceStates().pipeline.error).toBeNull();
    expect(app.hasDegradedResources()).toBe(false);
  });

  describe('Import Backup UX', () => {
    it('handles import success: clears filters, sets tab to queue, shows count toast', async () => {
      app.searchQuery.set('senior');
      app.trackerFilter.set('applied');
      app.loadTracker();

      const mockReport = {
        status: 'success',
        report: {
          imported_applications: 5,
          merged_db_records: 12,
          imported_applied: 2,
        },
      };
      mockApi.importBackup = vi.fn().mockReturnValue(of(mockReport));

      const fakeFile = new File(['mock'], 'backup.zip', { type: 'application/zip' });
      const mockEvent = { target: { files: [fakeFile], value: 'backup.zip' } } as unknown as Event;

      await app.uploadBackup(mockEvent);

      expect(app.isImporting()).toBe(false);
      expect(app.searchQuery()).toBe('');
      expect(app.trackerFilter()).toBe('');
      expect(app.activeTab()).toBe('applications');
      expect(app.toast().visible).toBe(true);
      expect(app.toast().type).toBe('success');
      expect(app.toast().message).toContain('5 applications and 12 records');

      // Tracker rows loaded before the import belong to the old filter and data.
      app.selectTab('tracker');
      expect(vi.mocked(mockApi.getTracker!).mock.calls.map((call: any[]) => call[0])).toEqual([
        'applied',
        '',
      ]);
    });

    it('drops a tracker response that was requested before the import', async () => {
      const beforeImport = new Subject<any>();
      mockApi.getTracker = vi
        .fn()
        .mockReturnValueOnce(beforeImport)
        .mockReturnValue(of({ records: [{ job_url: 'new' }], total: 1, version: '2' }));
      mockApi.importBackup = vi
        .fn()
        .mockReturnValue(of({ report: { imported_applications: 1, merged_db_records: 1 } }));

      app.selectTab('metrics');
      app.selectTab('applications');
      const fakeFile = new File(['mock'], 'backup.zip', { type: 'application/zip' });
      await app.uploadBackup({
        target: { files: [fakeFile], value: 'backup.zip' },
      } as unknown as Event);
      beforeImport.next({ records: [{ job_url: 'old' }], total: 1, version: '1' });
      beforeImport.complete();

      app.selectTab('tracker');
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['new']);
    });

    it('warns when import contains zero applications and zero records', async () => {
      const emptyReport = {
        status: 'success',
        report: {
          imported_applications: 0,
          merged_db_records: 0,
          imported_applied: 0,
        },
      };
      mockApi.importBackup = vi.fn().mockReturnValue(of(emptyReport));

      const fakeFile = new File(['mock'], 'empty.zip', { type: 'application/zip' });
      const mockEvent = { target: { files: [fakeFile], value: 'empty.zip' } } as unknown as Event;

      await app.uploadBackup(mockEvent);

      expect(app.toast().type).toBe('warning');
      expect(app.toast().message).toContain('0 applications or records');
    });

    it('handles import failure cleanly: shows sanitized error toast and resets isImporting', async () => {
      mockApi.importBackup = vi
        .fn()
        .mockReturnValue(
          throwError(() => ({ status: 400, error: { detail: 'Corrupted zip file' } })),
        );

      const fakeFile = new File(['mock'], 'bad.zip', { type: 'application/zip' });
      const mockEvent = { target: { files: [fakeFile], value: 'bad.zip' } } as unknown as Event;

      await app.uploadBackup(mockEvent);

      expect(app.isImporting()).toBe(false);
      expect(app.toast().visible).toBe(true);
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toBe('Corrupted zip file');
    });

    it('reports import-success-but-refresh-failed with warning directing user to retry', async () => {
      const mockReport = {
        status: 'success',
        report: { imported_applications: 4, merged_db_records: 4 },
      };
      mockApi.importBackup = vi.fn().mockReturnValue(of(mockReport));

      mockApi.getApplications = vi
        .fn()
        .mockReturnValue(throwError(() => ({ status: 500, error: { detail: 'Database down' } })));

      const fakeFile = new File(['mock'], 'apps.zip', { type: 'application/zip' });
      const mockEvent = { target: { files: [fakeFile], value: 'apps.zip' } } as unknown as Event;

      await app.uploadBackup(mockEvent);

      expect(app.isImporting()).toBe(false);
      expect(app.resourceStates().applications.status).toBe('error');
      expect(app.toast().type).toBe('warning');
      expect(app.toast().message).toContain('dashboard refresh failed');
    });

    it('constructs a same-origin websocket URL without legacy viewer query parameters', () => {
      const url = (app as any).websocketUrl() as string;
      expect(url).toMatch(/^ws:\/\//);
      expect(url).toContain('/browser/websockify');
      expect(url).not.toMatch(/[?&](token|path|resize|reconnect)=/);
    });

    it('defaults to Fit Overview and supports explicit Touch Navigate mode', () => {
      app.openTakeoverModal();
      expect(app.vncMode()).toBe('fit');
      (app as any).rfb = mockRfb;
      app.setVncMode('pan');
      expect(mockRfb.scaleViewport).toBe(false);
      expect(mockRfb.clipViewport).toBe(true);
      expect(mockRfb.dragViewport).toBe(true);
      app.setVncMode('fit');
      expect(mockRfb.scaleViewport).toBe(true);
      expect(mockRfb.clipViewport).toBe(false);
      expect(mockRfb.dragViewport).toBe(false);
    });

    it('prevents duplicate clients and tears down the client when the viewer closes', async () => {
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      app.openTakeoverModal();
      (app as any).vncTarget = { nativeElement: document.createElement('div') };
      (app as any).connectRfb();
      (app as any).connectRfb();
      await Promise.resolve();
      await Promise.resolve();
      expect(mockVncFactory).toHaveBeenCalledTimes(1);
      expect(mockVncFactory).toHaveBeenCalledWith(
        expect.any(HTMLElement),
        expect.stringContaining('/browser/websockify'),
        { password: 'testpass' },
      );
      app.closeTakeoverModal();
      expect(mockRfb.removeEventListener).toHaveBeenCalledTimes(3);
      expect(mockRfb.disconnect).toHaveBeenCalledTimes(1);
      expect(app.vncConnection()).toBe('idle');
    });

    it('retries unclean disconnects with a bounded budget but not clean disconnects', async () => {
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      app.openTakeoverModal();
      (app as any).vncTarget = { nativeElement: document.createElement('div') };
      (app as any).onRfbDisconnect(new CustomEvent('disconnect', { detail: { clean: false } }));
      expect(app.vncConnection()).toBe('reconnecting');
      expect(app.vncRetryCount()).toBe(1);
      vi.advanceTimersByTime(1000);
      await Promise.resolve();
      await Promise.resolve();
      expect(mockVncFactory).toHaveBeenCalledTimes(1);
      (app as any).onRfbDisconnect(new CustomEvent('disconnect', { detail: { clean: true } }));
      expect(app.vncConnection()).toBe('disconnected');
      expect(app.vncError()).toContain('Retry connection');
    });

    it('sends remote page keys and exact text only while connected with an active lease', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      app.sendRemotePage('up');
      app.sendRemotePage('down');
      app.vncInputText.set('  hello remote  ');
      app.pasteTextToRemote();
      app.sendRemoteEnter();
      expect(mockRfb.sendKey).toHaveBeenNthCalledWith(1, 0xff55, 'PageUp');
      expect(mockRfb.sendKey).toHaveBeenNthCalledWith(2, 0xff56, 'PageDown');
      expect(mockRfb.clipboardPasteFrom).toHaveBeenCalledWith('  hello remote  ');
      expect(mockRfb.sendKey).toHaveBeenNthCalledWith(3, 0xff0d, 'Enter');
    });

    it('enables pointer input for the current owner without swallowing a Touch Navigate tap', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      (app as any).takeoverInputRevoked = false;
      mockRfb.viewOnly = true;

      app.setVncMode('pan');
      app.onVncPointerDown(new Event('pointerdown') as PointerEvent);

      expect(app.vncInputEnabled()).toBe(true);
      expect(mockRfb.viewOnly).toBe(false);
      expect(mockRfb.focus).toHaveBeenCalledWith({ preventScroll: true });
      expect(mockRfb.dragViewport).toBe(true);
    });

    it('keeps pointer input read-only and exposes the lease explanation for a non-owner', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: false } as any);
      (app as any).takeoverInputRevoked = false;

      app.onVncPointerDown(new Event('pointerdown') as PointerEvent);

      expect(app.vncInputEnabled()).toBe(false);
      expect(mockRfb.viewOnly).toBe(true);
      expect(app.vncTakeoverHint()).toContain('another operator');
      expect(mockRfb.focus).not.toHaveBeenCalled();
    });

    it('keeps remote controls disabled when another viewer owns the active lease', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: false } as any);
      (app as any).takeoverInputRevoked = false;

      expect(app.vncInputEnabled()).toBe(false);
      app.sendRemotePage('up');
      app.sendRemoteEnter();
      expect(mockRfb.sendKey).not.toHaveBeenCalled();
    });

    it('derives takeover expiry from the server lease for every viewer', () => {
      vi.setSystemTime(new Date('2026-09-15T12:00:00.000Z'));
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          is_takeover_active: true,
          is_current_owner: false,
          owner: 'another-operator',
          expires_at: '2026-09-15T12:02:05.000Z',
        }),
      );

      app.refreshTakeoverStatus();

      expect(app.takeoverCountdown()).toBe(125);
      expect(app.takeoverLeaseLabel()).toBe(
        'Another operator controls this session · expires in 2:05',
      );

      vi.setSystemTime(new Date('2026-09-15T12:01:05.000Z'));
      expect(app.takeoverLeaseLabel()).toBe(
        'Another operator controls this session · expires in 1:00',
      );
    });

    it('revokes remote input immediately when release, expiry, or status refresh fails', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      (app as any).takeoverInputRevoked = false;
      mockRfb.viewOnly = false;

      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(of({ is_takeover_active: true }));
      app.releaseTakeover();
      expect(app.takeoverStatus()?.is_takeover_active).toBe(false);
      expect(app.vncInputEnabled()).toBe(false);
      expect(mockRfb.viewOnly).toBe(true);

      app.takeoverStatus.set({ is_takeover_active: true } as any);
      (app as any).takeoverInputRevoked = false;
      mockRfb.viewOnly = false;
      app.vncModalOpen.set(true);
      app.takeoverCountdown.set(1);
      (app as any).startTakeoverTimer();
      vi.advanceTimersByTime(1000);
      expect(app.vncInputEnabled()).toBe(false);
      expect(mockRfb.viewOnly).toBe(true);

      app.takeoverStatus.set({ is_takeover_active: true } as any);
      (app as any).takeoverInputRevoked = false;
      mockRfb.viewOnly = false;
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(throwError(() => new Error('offline')));
      app.refreshTakeoverStatus();
      expect(app.takeoverStatus()?.is_takeover_active).toBe(true);
      expect(app.takeoverStatusUnknown()).toBe(true);
      expect(app.vncInputEnabled()).toBe(false);
      expect(mockRfb.viewOnly).toBe(true);
    });

    it('keeps Unicode text instead of sending lossy VNC clipboard data', () => {
      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      (app as any).takeoverInputRevoked = false;
      app.vncInputText.set('Resume 🚀');

      app.pasteTextToRemote();

      expect(mockRfb.clipboardPasteFrom).not.toHaveBeenCalled();
      expect(app.vncInputText()).toBe('Resume 🚀');
      expect(app.toast().message).toContain('Unicode characters');
    });

    it('requires an explicit claim after inactive status and resumes automation', () => {
      mockApi.claimTakeover = vi
        .fn()
        .mockReturnValue(of({ success: true, lease_seconds: 300, owner: 'operator' }));
      mockApi.resumeTakeover = vi
        .fn()
        .mockReturnValue(of({ success: true, message: 'Revalidation succeeded' }));

      // Case 1: Opening the modal verifies status but never blindly reclaims.
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          is_takeover_active: false,
          is_current_owner: false,
          expires_at: null,
        }),
      );
      app.takeoverStatus.set({ is_takeover_active: false } as any);
      app.openTakeoverModal();
      expect(app.vncModalOpen()).toBe(true);
      expect(mockApi.claimTakeover).not.toHaveBeenCalled();
      expect(app.takeoverCountdown()).toBe(0);

      // Case 2: When takeover is already active, opening modal does not re-claim
      mockApi.claimTakeover = vi.fn();
      mockApi.getTakeoverStatus = vi
        .fn()
        .mockReturnValue(of({ is_takeover_active: true, is_current_owner: true }));
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      (app as any).takeoverInputRevoked = false;
      app.openTakeoverModal();
      expect(mockApi.claimTakeover).not.toHaveBeenCalled();
      expect(mockApi.getTakeoverStatus).toHaveBeenCalled();

      // Case 3: Resume automation calls resumeTakeover and closes modal
      app.resumeFromTakeover();
      expect(mockApi.resumeTakeover).toHaveBeenCalled();
      expect(app.vncModalOpen()).toBe(false);
      expect(app.toast().message).toContain('Revalidation succeeded');
    });

    it('offers a recoverable claim state and keeps remote focus explicit', () => {
      mockApi.claimTakeover = vi
        .fn()
        .mockReturnValue(
          throwError(() => ({ status: 409, error: { detail: 'Another operator owns takeover' } })),
        );
      app.openTakeoverModal();
      app.retryTakeoverClaim();

      expect(app.vncClaimError()).toContain('Another operator owns takeover');
      expect(app.vncTakeoverHint()).toContain('Try again');
      expect(app.takeoverOwnerActionEnabled()).toBe(false);

      mockApi.claimTakeover = vi.fn().mockReturnValue(of({ success: true, lease_seconds: 300 }));
      app.retryTakeoverClaim();
      expect(mockApi.claimTakeover).toHaveBeenCalledTimes(1);
      expect(app.vncClaimError()).toBeNull();

      (app as any).rfb = mockRfb;
      app.vncConnection.set('connected');
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      (app as any).takeoverInputRevoked = false;
      app.focusRemote();
      expect(mockRfb.focus).toHaveBeenCalledWith({ preventScroll: true });
    });

    it('traps reverse tab from the initially focused dialog container', () => {
      const dialog = document.createElement('div');
      dialog.tabIndex = -1;
      const first = document.createElement('button');
      const last = document.createElement('button');
      dialog.append(first, last);
      document.body.append(dialog);
      (app as any).vncDialog = { nativeElement: dialog };
      dialog.focus();

      const event = new KeyboardEvent('keydown', {
        key: 'Tab',
        shiftKey: true,
        cancelable: true,
      });
      app.onVncDialogKeydown(event);

      expect(event.defaultPrevented).toBe(true);
      expect(document.activeElement).toBe(last);
      dialog.remove();
    });

    it('renders a readable mobile takeover dialog with remote controls and no iframe', () => {
      mockApi.claimTakeover = vi
        .fn()
        .mockReturnValue(of({ success: true, lease_seconds: 300, owner: 'operator' }));
      app.openTakeoverModal();
      fixture.detectChanges();

      const backdrop = fixture.nativeElement.querySelector('.modal-backdrop');
      expect(backdrop.getAttribute('role')).toBe('dialog');
      expect(backdrop.getAttribute('aria-modal')).toBe('true');
      expect(backdrop.getAttribute('aria-labelledby')).toBe('vnc-viewer-title');
      expect(backdrop.className).toContain('p-0');
      expect(backdrop.className).toContain('sm:p-4');

      const dialog = fixture.nativeElement.querySelector('.vnc-dialog');
      expect(dialog.className).toContain('h-[100dvh]');
      expect(dialog.className).toContain('max-h-[100dvh]');
      expect(dialog.className).toContain('rounded-none');
      expect(dialog.className).toContain('sm:rounded-3xl');

      expect(fixture.nativeElement.querySelector('.touch-assist-bar')).toBeNull();
      expect(fixture.nativeElement.textContent).toContain('Touch Navigate');
      expect(fixture.nativeElement.textContent).toContain('Fit Overview');
      expect(fixture.nativeElement.textContent).toContain('Send text');
      expect(fixture.nativeElement.textContent).not.toContain('pinch-to-zoom');

      // Clean header elements
      const headerTitle = dialog.querySelector('h3');
      expect(headerTitle?.id).toBe('vnc-viewer-title');
      expect(headerTitle?.textContent).toContain('Browser Automation');
      expect(dialog.getAttribute('tabindex')).toBe('-1');

      const resumeBtn = Array.from(dialog.querySelectorAll('button')).find((button) =>
        (button as HTMLButtonElement).textContent?.includes('Resume'),
      );
      expect(resumeBtn).not.toBeUndefined();

      const targetContainer = dialog.querySelector('.vnc-target-shell');
      expect(targetContainer).not.toBeNull();
      expect(targetContainer?.getAttribute('style')).toContain('touch-action: none');
      expect(
        targetContainer?.querySelector('[aria-label="Remote browser display"]'),
      ).not.toBeNull();
      expect(targetContainer?.querySelector('iframe')).toBeNull();

      // Close modal
      const closeBtn = dialog.querySelector('button[aria-label="Close viewer"]');
      expect(closeBtn).not.toBeNull();
      closeBtn.click();
      fixture.detectChanges();
      expect(app.vncModalOpen()).toBe(false);
    });

    it('keeps takeover actions reachable by wrapping the compact mobile header', () => {
      app.automationStatus.set({ step: 'auth_required' } as any);
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      app.openTakeoverModal();
      fixture.detectChanges();

      const dialog = fixture.nativeElement.querySelector('.vnc-dialog') as HTMLElement;
      const actions = dialog.querySelector('[aria-label="Takeover actions"]') as HTMLElement;
      const buttons = Array.from(actions.querySelectorAll('button')) as HTMLButtonElement[];

      expect(actions.className).toContain('vnc-action-row');
      expect(buttons).toHaveLength(3);
      expect(buttons.every((button) => button.className.includes('min-h-11'))).toBe(true);
      expect(buttons.some((button) => button.textContent?.includes('Reopen Auth'))).toBe(true);
      expect(dialog.querySelector('button[aria-label="Close viewer"]')).not.toBeNull();
    });

    it('parses legacy naive, UTC, and offset lease timestamps as the same instant', () => {
      vi.setSystemTime(new Date('2026-09-19T19:54:55Z'));
      const parse = vi.spyOn(Date, 'parse');
      const secondsUntil = (value: string) => (app as any).takeoverSecondsUntil(value);

      expect(secondsUntil('2026-09-19 19:59:55')).toBe(300);
      expect(secondsUntil('2026-09-19T19:59:55Z')).toBe(300);
      expect(secondsUntil('2026-09-19T21:59:55+02:00')).toBe(300);
      expect(parse).toHaveBeenNthCalledWith(1, '2026-09-19T19:59:55Z');
      expect(parse).toHaveBeenNthCalledWith(2, '2026-09-19T19:59:55Z');
      expect(parse).toHaveBeenNthCalledWith(3, '2026-09-19T21:59:55+02:00');
    });

    it('keeps a freshly claimed legacy UTC lease active and arms renewal', () => {
      vi.setSystemTime(new Date('2026-09-19T19:54:55Z'));
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          status: 'success',
          is_takeover_active: true,
          is_current_owner: true,
          owner: 'operator',
          expires_at: '2026-09-19 19:59:55',
          is_paused: true,
          is_stopped: false,
          read_only: false,
        }),
      );
      mockApi.claimTakeover = vi.fn().mockReturnValue(of({ success: true, lease_seconds: 300 }));
      app.vncModalOpen.set(true);

      app.claimTakeover();

      expect(app.takeoverCountdown()).toBe(300);
      expect((app as any).takeoverRenewTimerId).not.toBeNull();
      vi.advanceTimersByTime(1_000);
      expect(app.takeoverStatus()?.is_takeover_active).toBe(true);
      vi.advanceTimersByTime(59_000);
      expect(mockApi.renewTakeover).toHaveBeenCalledWith(300);
    });

    it('renews the current owner before expiry and stops after modal close', () => {
      const renewedExpiry = new Date(Date.now() + 300_000).toISOString();
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          status: 'success',
          is_takeover_active: true,
          is_current_owner: true,
          owner: 'operator',
          expires_at: new Date(Date.now() + 300_000).toISOString(),
          read_only: false,
        }),
      );
      mockApi.renewTakeover = vi.fn().mockReturnValue(
        of({
          status: 'success',
          owner: 'operator',
          expires_at: renewedExpiry,
          lease_seconds: 300,
        }),
      );

      app.openTakeoverModal();
      vi.advanceTimersByTime(60_000);

      expect(mockApi.renewTakeover).toHaveBeenCalledWith(300);
      expect(app.takeoverStatus()?.expires_at).toBe(renewedExpiry);
      expect(app.takeoverOwnerActionEnabled()).toBe(true);

      app.closeTakeoverModal();
      vi.advanceTimersByTime(120_000);
      expect(mockApi.renewTakeover).toHaveBeenCalledTimes(1);
    });

    it('stops the takeover countdown on modal close and ignores queued ticks', () => {
      const expiresAt = new Date(Date.now() + 300_000).toISOString();
      app.vncModalOpen.set(true);
      app.takeoverStatus.set({
        status: 'success',
        is_takeover_active: true,
        is_current_owner: true,
        owner: 'operator',
        expires_at: expiresAt,
        is_paused: true,
        is_stopped: false,
        read_only: false,
      } satisfies TakeoverStatus);
      app.takeoverCountdown.set(300);
      (app as any).startTakeoverTimer();
      const markInactive = vi.spyOn(app as any, 'markTakeoverInactive');

      app.closeTakeoverModal();
      const callsAfterClose = markInactive.mock.calls.length;
      vi.advanceTimersByTime(2_000);

      expect((app as any).takeoverTimerId).toBeNull();
      expect(markInactive.mock.calls.length).toBe(callsAfterClose);
    });

    it('ignores a pre-renewal status response after a successful renewal', () => {
      const delayedStatus = new Subject<any>();
      const renewal = new Subject<any>();
      const originalExpiry = new Date(Date.now() + 120_000).toISOString();
      const renewedExpiry = new Date(Date.now() + 300_000).toISOString();
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(delayedStatus);
      mockApi.renewTakeover = vi.fn().mockReturnValue(renewal);
      app.vncModalOpen.set(true);
      app.takeoverStatus.set({
        status: 'success',
        is_takeover_active: true,
        is_current_owner: true,
        owner: 'operator',
        expires_at: originalExpiry,
        is_paused: true,
        is_stopped: false,
        read_only: false,
      } satisfies TakeoverStatus);
      (app as any).takeoverInputRevoked = false;

      app.refreshTakeoverStatus();
      (app as any).renewTakeoverLease();
      renewal.next({
        status: 'success',
        owner: 'operator',
        expires_at: renewedExpiry,
        lease_seconds: 300,
      });
      delayedStatus.next({
        status: 'success',
        is_takeover_active: false,
        is_current_owner: false,
        owner: null,
        expires_at: null,
        read_only: true,
      });

      expect(app.takeoverStatus()?.expires_at).toBe(renewedExpiry);
      expect(app.takeoverStatus()?.is_takeover_active).toBe(true);
      expect(app.takeoverStatus()?.is_current_owner).toBe(true);
      expect(app.takeoverOwnerActionEnabled()).toBe(true);
    });

    it('preserves lease context and requires fresh status after renewal failure', () => {
      const expiresAt = new Date(Date.now() + 300_000).toISOString();
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          status: 'success',
          is_takeover_active: true,
          is_current_owner: true,
          owner: 'operator',
          expires_at: expiresAt,
          read_only: false,
        }),
      );
      mockApi.renewTakeover = vi
        .fn()
        .mockReturnValue(throwError(() => ({ status: 401, error: { detail: 'expired' } })));

      app.openTakeoverModal();
      (app as any).renewTakeoverLease();

      expect(mockApi.renewTakeover).toHaveBeenCalledWith(300);
      expect(app.takeoverStatusUnknown()).toBe(true);
      expect(app.takeoverStatus()?.owner).toBe('operator');
      expect(app.takeoverStatus()?.expires_at).toBe(expiresAt);
      expect(app.takeoverOwnerActionEnabled()).toBe(false);
      expect(mockApi.claimTakeover).not.toHaveBeenCalled();
      expect(app.vncTakeoverHint()).toContain('Access/session verification failed');

      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          status: 'success',
          is_takeover_active: true,
          is_current_owner: true,
          owner: 'operator',
          expires_at: expiresAt,
          read_only: false,
        }),
      );
      app.retryTakeoverStatus();
      expect(app.takeoverStatusUnknown()).toBe(false);
      expect(app.takeoverOwnerActionEnabled()).toBe(true);
    });

    it('ignores a stale renewal response after the viewer closes', () => {
      const renewal = new Subject<any>();
      const expiresAt = new Date(Date.now() + 300_000).toISOString();
      mockApi.getTakeoverStatus = vi.fn().mockReturnValue(
        of({
          status: 'success',
          is_takeover_active: true,
          is_current_owner: true,
          owner: 'operator',
          expires_at: expiresAt,
          read_only: false,
        }),
      );
      mockApi.renewTakeover = vi.fn().mockReturnValue(renewal);

      app.openTakeoverModal();
      vi.advanceTimersByTime(60_000);
      app.closeTakeoverModal();
      renewal.next({
        status: 'success',
        owner: 'operator',
        expires_at: new Date(Date.now() + 300_000).toISOString(),
        lease_seconds: 300,
      });

      expect(app.takeoverStatus()?.expires_at).toBe(expiresAt);
    });

    it('ignores stale takeover status responses across claim and release generations', () => {
      const beforeClaim = new Subject<any>();
      const afterClaim = new Subject<any>();
      const beforeRelease = new Subject<any>();
      const afterRelease = new Subject<any>();
      mockApi.getTakeoverStatus = vi
        .fn()
        .mockReturnValueOnce(beforeClaim)
        .mockReturnValueOnce(afterClaim)
        .mockReturnValueOnce(beforeRelease)
        .mockReturnValueOnce(afterRelease);
      mockApi.claimTakeover = vi.fn().mockReturnValue(of({ lease_seconds: 300 }));
      mockApi.releaseTakeover = vi.fn().mockReturnValue(of({ success: true }));

      app.refreshTakeoverStatus();
      app.claimTakeover();
      beforeClaim.next({ is_takeover_active: false });
      afterClaim.next({ is_takeover_active: true, owner: 'operator', is_current_owner: true });
      expect(app.takeoverStatus()?.is_takeover_active).toBe(true);

      app.releaseTakeover();
      beforeRelease.next({
        is_takeover_active: true,
        owner: 'operator',
        is_current_owner: true,
      });
      afterRelease.next({ is_takeover_active: false, owner: null, is_current_owner: false });
      expect(app.takeoverStatus()?.is_takeover_active).toBe(false);
    });
  });

  describe('Unified Applications Dashboard', () => {
    it('switches status filter pills and loads filtered applications', () => {
      mockApi.getApplications = vi.fn().mockReturnValue(
        of({
          items: [
            {
              id: 'app-queued-1',
              company: 'Stripe',
              title: 'Infrastructure Engineer',
              job_url: 'https://stripe.com/jobs/1',
              cv_filename: 'cv.pdf',
              has_cover_letter: true,
              cover_letter_preview: 'Preview',
              pdf_url: '/files/cv.pdf',
              created_at: '2026-09-12',
              status: 'pending',
              job_state: 'ready',
              job_id: 'job-1',
            },
          ],
          total: 1,
          counts: { all: 10, queued: 1, action_required: 0, pending: 8, applied: 1, skipped: 0 },
        }),
      );

      app.setAppFilter('queued');
      expect(app.appFilter()).toBe('queued');
      expect(mockApi.getApplications).toHaveBeenCalledWith('', 24, 0, undefined, 'queued');
      expect(app.applications()).toHaveLength(1);
      expect(app.appFilterCounts().all).toBe(10);
      expect(app.appFilterCounts().queued).toBe(1);
    });

    it('toggles multi-selection and executes bulk enqueue', () => {
      app.applications.set([
        {
          id: 'app-1',
          company: 'GitHub',
          title: 'Staff Engineer',
          job_url: 'https://github.com/jobs/1',
          cv_filename: '',
          has_cover_letter: false,
          cover_letter_preview: '',
          pdf_url: '',
          created_at: '2026-09-12',
        },
        {
          id: 'app-2',
          company: 'Vercel',
          title: 'Frontend Engineer',
          job_url: 'https://vercel.com/jobs/2',
          cv_filename: '',
          has_cover_letter: false,
          cover_letter_preview: '',
          pdf_url: '',
          created_at: '2026-09-12',
        },
      ]);

      expect(app.isAllAppsSelected()).toBe(false);
      app.toggleSelectAllApps();
      expect(app.isAllAppsSelected()).toBe(true);
      expect(app.selectedAppCount()).toBe(2);

      mockApi.batchApply = vi.fn().mockReturnValue(of({ status: 'queued', queued_count: 2 }));
      app.queueSelectedApps();
      expect(mockApi.batchApply).toHaveBeenCalledWith(2, 'assisted', ['app-1', 'app-2']);
      expect(app.selectedAppCount()).toBe(0);
      expect(app.toast().visible).toBe(true);
      expect(app.toast().message).toContain('Enqueued 2 selected applications');
    });

    it('toggles queue status for a single application', () => {
      mockApi.cancelJob = vi.fn().mockReturnValue(of({ status: 'cancelled' }));
      const queuedApp = {
        id: 'app-queued',
        company: 'Figma',
        title: 'Design Technologist',
        job_url: 'https://figma.com/jobs/1',
        cv_filename: '',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-09-12',
        job_id: 'job-figma',
        job_state: 'ready',
      };

      app.toggleQueueApp(queuedApp);
      expect(mockApi.cancelJob).toHaveBeenCalledWith('job-figma');
      expect(app.toast().message).toContain('Cancelled queue job for Figma');

      mockApi.batchApply = vi.fn().mockReturnValue(of({ status: 'queued' }));
      const unqueuedApp = {
        id: 'app-unqueued',
        company: 'Canva',
        title: 'Web Engineer',
        job_url: 'https://canva.com/jobs/2',
        cv_filename: '',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-09-12',
      };
      app.toggleQueueApp(unqueuedApp);
      expect(mockApi.batchApply).toHaveBeenCalledWith(1, 'assisted', ['app-unqueued']);
      expect(app.toast().message).toContain('Enqueued Canva');
    });

    it('keeps mutating takeover actions disabled for a non-owner viewer', () => {
      app.takeoverStatus.set({
        is_takeover_active: true,
        owner: 'other@example.test',
        is_current_owner: false,
      } as any);
      app.openTakeoverModal();
      app.takeoverStatus.set({
        is_takeover_active: true,
        owner: 'other@example.test',
        is_current_owner: false,
      } as any);
      app.notifService.isPaused.set(false);
      mockApi.pauseAutomation = vi.fn();
      app.pauseAutomation();
      app.reopenAuthSession();
      app.resumeFromTakeover();
      app.releaseTakeover();
      expect(app.runtimeActionEnabled()).toBe(false);
      expect(mockApi.pauseAutomation).not.toHaveBeenCalled();
      expect(mockApi.reopenAuthSession).not.toHaveBeenCalled();
      expect(mockApi.resumeTakeover).not.toHaveBeenCalled();
      expect(mockApi.releaseTakeover).not.toHaveBeenCalled();
      expect(app.vncModalOpen()).toBe(true);

      app.takeoverStatus.set({ is_takeover_active: false, is_current_owner: false } as any);
      expect(app.runtimeActionEnabled()).toBe(true);
      app.takeoverStatus.set({ is_takeover_active: true, is_current_owner: true } as any);
      expect(app.runtimeActionEnabled()).toBe(true);
    });

    it('opens takeover modal when action is required and stores activeTakeoverJobId', () => {
      mockApi.claimTakeover = vi
        .fn()
        .mockReturnValue(of({ status: 'claimed', lease_seconds: 300 }));
      mockApi.reopenAuthSession = vi
        .fn()
        .mockReturnValue(of({ status: 'ok', message: 'Reopened' }));
      mockApi.resumeTakeover = vi.fn().mockReturnValue(of({ status: 'ok', message: 'Resumed' }));
      app.takeoverStatus.set({ is_takeover_active: false, is_current_owner: false } as any);
      mockApi.getTakeoverStatus = vi
        .fn()
        .mockReturnValue(of({ is_takeover_active: true, is_current_owner: true }));

      app.openTakeoverForJob('job-action-needed');
      expect(mockApi.claimTakeover).not.toHaveBeenCalled();
      expect(app.vncModalOpen()).toBe(true);
      expect(app.activeTakeoverJobId()).toBe('job-action-needed');

      app.reopenAuthSession();
      expect(mockApi.reopenAuthSession).toHaveBeenCalledWith('job-action-needed');

      app.openTakeoverForJob('job-action-needed');
      app.resumeFromTakeover();
      expect(mockApi.resumeTakeover).toHaveBeenCalledWith('job-action-needed');

      app.closeTakeoverModal();
      expect(app.activeTakeoverJobId()).toBeNull();
    });

    it('evaluates isAppCancellable accurately across queue states', () => {
      const activeApp = {
        id: 'app-active',
        company: 'Stripe',
        title: 'API Engineer',
        job_url: 'https://stripe.com/jobs/1',
        cv_filename: '',
        has_cover_letter: false,
        cover_letter_preview: '',
        pdf_url: '',
        created_at: '2026-09-12',
        job_id: 'job-stripe',
        job_state: 'filling',
      };
      expect(app.isAppCancellable(activeApp)).toBe(true);

      const readyApp = { ...activeApp, job_state: 'ready' };
      expect(app.isAppCancellable(readyApp)).toBe(true);

      const completedApp = { ...activeApp, job_state: 'completed' };
      expect(app.isAppCancellable(completedApp)).toBe(false);

      const unqueuedApp = { ...activeApp, job_id: undefined, job_state: undefined };
      expect(app.isAppCancellable(unqueuedApp)).toBe(false);
    });

    it('clears selectedAppIds when switching app filter', () => {
      app.selectedAppIds.set(new Set(['app-1', 'app-2']));
      expect(app.selectedAppCount()).toBe(2);

      app.setAppFilter('applied');
      expect(app.appFilter()).toBe('applied');
      expect(app.selectedAppCount()).toBe(0);
      expect(app.selectedAppIds().size).toBe(0);
    });

    it('displays count when queueAllPending succeeds with count response', () => {
      mockApi.batchRequeue = vi.fn().mockReturnValue(of({ success: true, count: 5 }));
      app.queueAllPending();
      expect(mockApi.batchRequeue).toHaveBeenCalledWith({
        requeue_all: true,
        status_filter: 'pending',
      });
      expect(app.toast().visible).toBe(true);
      expect(app.toast().message).toContain('Enqueued 5 pending applications!');
    });

    it('shows an error when a single requeue matches nothing', () => {
      mockApi.requeue = vi.fn().mockReturnValue(of({ requeued: false, count: 0 }));
      app.requeueApp({ job_url: 'https://example.test/1', folder_name: '' } as never);
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('Nothing was requeued');
    });

    it('shows an error when the requeue request fails', () => {
      mockApi.requeue = vi
        .fn()
        .mockReturnValue(throwError(() => ({ error: { detail: 'disk full' } })));
      app.requeueApp({
        job_url: 'https://example.test/1',
        folder_name: 'pkg-1',
        status: 'applied',
        state_revision: 5,
      } as never);
      expect(mockApi.requeue).toHaveBeenCalledWith('https://example.test/1', 'pkg-1', 'applied', 5);
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('disk full');
    });

    it('shows the API error when markDone fails and sends expected state', () => {
      app.applications.set([
        {
          id: 'app-1',
          company: 'Nova',
          title: 'Engineer',
          job_url: 'https://example.test/1',
          cv_filename: 'cv.pdf',
          has_cover_letter: false,
          cover_letter_preview: '',
          pdf_url: '',
          created_at: '2026-12-27',
          status: 'pending',
          job_state: '',
          folder_name: 'pkg-1',
          state_revision: 3,
        },
      ]);
      mockApi.markDone = vi.fn().mockReturnValue(
        throwError(() => ({
          status: 409,
          error: {
            detail:
              'Application package pkg-1 has no APPLY_HERE.txt link. Open the pkg-1 folder, add APPLY_HERE.txt with the job URL, and try again.',
          },
        })),
      );
      app.markDone('app-1');
      expect(mockApi.markDone).toHaveBeenCalledWith('app-1', {
        expected_status: 'pending',
        expected_job_state: '',
        expected_revision: 3,
      });
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('Open the pkg-1 folder');

      mockApi.markDone = vi.fn();
      app.applications.set([{ ...app.applications()[0], state_revision: undefined }]);
      app.markDone('app-1');
      expect(mockApi.markDone).not.toHaveBeenCalled();
      expect(app.toast().message).toContain('out of date');

      mockApi.requeue = vi.fn();
      app.requeueApp({
        id: 'app-1',
        job_url: 'https://example.test/1',
        folder_name: 'pkg-1',
        status: 'applied',
      } as never);
      expect(mockApi.requeue).not.toHaveBeenCalled();
      expect(app.toast().message).toContain('out of date');
    });

    it('shows an error when queueAllPending requeues nothing', () => {
      mockApi.batchRequeue = vi.fn().mockReturnValue(of({ success: true, count: 0 }));
      app.queueAllPending();
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('Nothing was requeued');
    });

    it('shows an error when sendAllToQueue requeues nothing', () => {
      vi.spyOn(window, 'confirm').mockReturnValue(true);
      mockApi.batchRequeue = vi.fn().mockReturnValue(of({ success: true, count: 0 }));
      app.trackerRecords.set([{ job_url: 'https://example.test/1' }] as never);
      app.sendAllToQueue();
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('Nothing was requeued');
    });

    it('lets the server select every row when the tracker has more pages', () => {
      vi.spyOn(window, 'confirm').mockReturnValue(true);
      mockApi.batchRequeue = vi.fn().mockReturnValue(of({ success: true, count: 900 }));
      app.trackerRecords.set([{ job_url: 'https://example.test/1' }] as never);
      app.trackerTotal.set(900);
      app.sendAllToQueue();
      expect(mockApi.batchRequeue).toHaveBeenCalledWith({
        exclude_dismissed: true,
        requeue_all: true,
        status_filter: undefined,
      });
    });

    const httpError = (detail: string) =>
      throwError(() => ({ status: 409, message: 'Http failure response', error: { detail } }));

    it('shows why a tracker status update failed', () => {
      mockApi.updateTrackerStatus = vi.fn().mockReturnValue(httpError('No tracked application'));
      app.updateTrackerStatus('https://example.test/1', 'rejected');
      expect(app.toast().type).toBe('error');
      expect(app.toast().message).toContain('No tracked application');
    });

    it('shows the server count and skips for selected applications', () => {
      mockApi.batchApply = vi
        .fn()
        .mockReturnValue(of({ status: 'queued', queued_count: 1, skipped: [{ app_id: 'b' }] }));
      app.selectedAppIds.set(new Set(['a', 'b']));
      app.queueSelectedApps();
      expect(app.toast().type).toBe('warning');
      expect(app.toast().message).toContain('Enqueued 1 selected applications, skipped 1');
    });

    it('shows why selected applications were not queued', () => {
      mockApi.batchApply = vi.fn().mockReturnValue(httpError('Automation is paused.'));
      app.selectedAppIds.set(new Set(['a']));
      app.queueSelectedApps();
      expect(app.toast().message).toContain('Automation is paused.');
    });

    it('shows the server message for batch apply', () => {
      mockApi.batchApply = vi
        .fn()
        .mockReturnValue(of({ message: 'Queued 2 applications for offline preview.' }));
      app.triggerBatchApply();
      expect(app.toast().message).toBe('Queued 2 applications for offline preview.');
    });

    it('shows the server message for a single apply', () => {
      mockApi.applyForJob = vi
        .fn()
        .mockReturnValue(of({ message: 'Queued Acme for an offline preview.' }));
      app.applyForJob('a', 'assisted');
      expect(app.toast().message).toBe('Queued Acme for an offline preview.');
    });

    it('warns about pipeline settings that were not used', () => {
      mockApi.runPipeline = vi
        .fn()
        .mockReturnValue(of({ unused_settings: ['auto_apply', 'site: glassdoor'] }));
      app.startPipeline();
      expect(app.toast().type).toBe('warning');
      expect(app.toast().message).toContain('Not used: auto_apply, site: glassdoor');
    });

    it('triggers export CSV URL download', () => {
      const clickSpy = vi.fn();
      const mockAnchor = {
        href: '',
        setAttribute: vi.fn(),
        click: clickSpy,
      } as unknown as HTMLAnchorElement;

      vi.spyOn(document, 'createElement').mockReturnValue(mockAnchor);
      vi.spyOn(document.body, 'appendChild').mockImplementation(() => mockAnchor);
      vi.spyOn(document.body, 'removeChild').mockImplementation(() => mockAnchor);

      app.exportCsv();
      expect(mockAnchor.setAttribute).toHaveBeenCalledWith('download', 'applications_tracker.csv');
      expect(clickSpy).toHaveBeenCalled();
    });

    it('memoizes SafeResourceUrl per URL to prevent iframe reloads on change detection', () => {
      const first = app.resolveSafeFileUrl('/api/resume/main.pdf');
      const second = app.resolveSafeFileUrl('/api/resume/main.pdf');
      const other = app.resolveSafeFileUrl('/files/applications/a/cv.pdf');
      expect(second).toBe(first);
      expect(other).not.toBe(first);
    });

    it('closes review modal, resume viewer, notifications drawer, and auth modal on Escape', () => {
      app.selectedApp.set({
        id: 'app-1',
        company: 'Acme',
        title: 'Engineer',
        job_url: 'https://example.com',
        cv_filename: '',
        cv_pdf_url: '',
        cover_letter: '',
        tailored_resume: {},
        bookmarklet: '',
        proof_screenshot_url: '',
        fail_screenshot_url: '',
      });
      app.onEscapeKey();
      expect(app.selectedApp()).toBeNull();

      app.resumeModalOpen.set(true);
      app.onEscapeKey();
      expect(app.resumeModalOpen()).toBe(false);

      app.authModalOpen.set(true);
      app.onEscapeKey();
      expect(app.authModalOpen()).toBe(false);

      app.notificationsDrawerOpen.set(true);
      app.onEscapeKey();
      expect(app.notificationsDrawerOpen()).toBe(false);
    });

    it('applies anywhere-wrapping on paused-banner title and message to avoid mobile overflow', () => {
      app.notifService.isPaused.set(true);
      app.automationStatus.set({
        is_active: false,
        is_paused: true,
        is_stopped: false,
        is_waiting_for_code: false,
        step: 'failed',
        company: 'Acme_Global_Engineering',
        title: 'Senior_Staff_Infrastructure_Reliability_Architect_Long_Token',
        message:
          'Failed_with_very_long_unbroken_token_https://example.com/very/long/path/without/spaces',
      } as any);
      fixture.detectChanges();

      const banner = fixture.nativeElement.querySelector('.paused-banner') as HTMLElement;
      expect(banner).toBeTruthy();
      const wrappedTexts = Array.from(banner.querySelectorAll('.\\[overflow-wrap\\:anywhere\\]'));
      expect(wrappedTexts.length).toBeGreaterThanOrEqual(2);
    });
  });

  describe('paged lists', () => {
    const rows = (...ids: string[]) => ids.map((id) => ({ id, job_url: id }));

    it('appends one page without refetching prior pages when dataset version matches', () => {
      mockApi.getApplications = vi
        .fn()
        .mockReturnValueOnce(of({ items: rows('a', 'b'), total: 4, version: '10' }))
        .mockReturnValueOnce(of({ items: rows('c', 'd'), total: 4, version: '10' }));
      app.loadApplications();
      app.loadMoreApplications();
      expect(vi.mocked(mockApi.getApplications).mock.calls).toEqual([
        ['', 24, 0, undefined, 'all'],
        ['', 24, 2, undefined, 'all'],
      ]);
      expect(app.applications().map((a) => a.id)).toEqual(['a', 'b', 'c', 'd']);

      mockApi.getTracker = vi
        .fn()
        .mockReturnValueOnce(of({ records: rows('a', 'b'), total: 4, version: '10:0' }))
        .mockReturnValueOnce(of({ records: rows('c', 'd'), total: 4, version: '10:0' }));
      app.loadTracker();
      app.loadMoreTracker();
      expect(vi.mocked(mockApi.getTracker).mock.calls).toEqual([
        ['', 150, 0],
        ['', 150, 2],
      ]);
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['a', 'b', 'c', 'd']);
    });

    it('restarts cleanly from page 1 when dataset version changes between pages', () => {
      mockApi.getApplications = vi
        .fn()
        .mockReturnValueOnce(of({ items: rows('a', 'b'), total: 3, version: '10' }))
        .mockReturnValueOnce(of({ items: rows('b', 'c'), total: 4, version: '11' }))
        .mockReturnValueOnce(of({ items: rows('new', 'a'), total: 4, version: '11' }))
        .mockReturnValueOnce(of({ items: rows('b', 'c'), total: 4, version: '11' }));
      app.loadApplications();
      app.loadMoreApplications();
      expect(vi.mocked(mockApi.getApplications).mock.calls).toEqual([
        ['', 24, 0, undefined, 'all'],
        ['', 24, 2, undefined, 'all'],
        ['', 24, 0, undefined, 'all'],
      ]);
      expect(app.applications().map((a) => a.id)).toEqual(['new', 'a']);
      expect(app.applicationsTotal()).toBe(4);
      expect(app.isLoadingMoreApps()).toBe(false);

      // Next Load More at matching version '11' appends cleanly without restarting.
      app.loadMoreApplications();
      expect(app.applications().map((a) => a.id)).toEqual(['new', 'a', 'b', 'c']);

      mockApi.getTracker = vi
        .fn()
        .mockReturnValueOnce(of({ records: rows('a', 'b'), total: 3, version: '10:0' }))
        .mockReturnValueOnce(of({ records: rows('c'), total: 2, version: '11:0' }))
        .mockReturnValueOnce(of({ records: rows('b', 'c'), total: 2, version: '11:0' }));
      app.loadTracker();
      app.loadMoreTracker();
      expect(vi.mocked(mockApi.getTracker).mock.calls).toEqual([
        ['', 150, 0],
        ['', 150, 2],
        ['', 150, 0],
      ]);
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['b', 'c']);
      expect(app.trackerTotal()).toBe(2);
      expect(app.isLoadingMoreTracker()).toBe(false);
    });

    it('drops a late answer for an older filter', () => {
      const apps = [new Subject<any>(), new Subject<any>()];
      const tracker = [new Subject<any>(), new Subject<any>()];
      mockApi.getApplications = vi.fn().mockReturnValueOnce(apps[0]).mockReturnValueOnce(apps[1]);
      mockApi.getTracker = vi.fn().mockReturnValueOnce(tracker[0]).mockReturnValueOnce(tracker[1]);
      app.loadApplications();
      app.setAppFilter('applied');
      app.loadTracker();
      app.loadTracker();
      const answer = (subject: Subject<any>, value: unknown) => {
        subject.next(value);
        subject.complete();
      };
      answer(apps[1], { items: rows('new'), total: 1, version: '2' });
      answer(tracker[1], { records: rows('new'), total: 1, version: '2:0' });
      answer(apps[0], { items: rows('old'), total: 1, version: '1' });
      tracker[0].error({ status: 500 });
      expect(app.applications().map((a) => a.id)).toEqual(['new']);
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['new']);
      expect(app.resourceStates().tracker.error).toBeNull();
    });

    it('blocks Load More while a filter change is in flight and drops mismatched query responses', () => {
      const answer = (subject: Subject<any>, value: unknown) => {
        subject.next(value);
        subject.complete();
      };

      const appliedPage1 = new Subject<any>();
      const appsMoreStale = new Subject<any>();
      mockApi.getApplications = vi
        .fn()
        .mockReturnValueOnce(of({ items: rows('a1', 'a2'), total: 10, version: '10' }))
        .mockReturnValueOnce(appliedPage1)
        .mockReturnValueOnce(appsMoreStale);

      app.loadApplications();
      app.setAppFilter('applied');
      // Clicking Load More while the new filter's page 1 is loading must be ignored.
      app.loadMoreApplications();
      expect(vi.mocked(mockApi.getApplications).mock.calls).toEqual([
        ['', 24, 0, undefined, 'all'],
        ['', 24, 0, undefined, 'applied'],
      ]);
      answer(appliedPage1, { items: rows('p1', 'p2'), total: 4, version: '10' });
      expect(app.applications().map((a) => a.id)).toEqual(['p1', 'p2']);

      // A response whose query key no longer matches must also be dropped.
      app.loadMoreApplications();
      app.searchQuery.set('rust');
      answer(appsMoreStale, { items: rows('p3', 'p4'), total: 4, version: '10' });
      expect(app.applications().map((a) => a.id)).toEqual(['p1', 'p2']);

      const trackerAppliedPage1 = new Subject<any>();
      const trackerMoreStale = new Subject<any>();
      mockApi.getTracker = vi
        .fn()
        .mockReturnValueOnce(of({ records: rows('t1', 't2'), total: 10, version: '10:0' }))
        .mockReturnValueOnce(trackerAppliedPage1)
        .mockReturnValueOnce(trackerMoreStale);

      app.loadTracker();
      app.trackerFilter.set('applied');
      app.loadTracker();
      app.loadMoreTracker();
      expect(vi.mocked(mockApi.getTracker).mock.calls).toEqual([
        ['', 150, 0],
        ['applied', 150, 0],
      ]);
      answer(trackerAppliedPage1, { records: rows('tp1', 'tp2'), total: 4, version: '10:0' });
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['tp1', 'tp2']);

      app.loadMoreTracker();
      app.trackerFilter.set('failed');
      answer(trackerMoreStale, { records: rows('tp3', 'tp4'), total: 4, version: '10:0' });
      expect(app.trackerRecords().map((r) => r.job_url)).toEqual(['tp1', 'tp2']);
    });
  });
});
