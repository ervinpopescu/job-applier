import { CommonModule } from '@angular/common';
import { Component, type OnInit, inject } from '@angular/core';
import { Router } from '@angular/router';
import { IconComponent } from '../../components/icon.component';
import { AuthSessionService } from '../../services/auth-session.service';
import { DashboardStateService } from '../../services/dashboard-state.service';

interface SitePlatformMeta {
  id: string;
  name: string;
  code: string;
  description: string;
  badgeClass: string;
}

const SITE_PLATFORMS: SitePlatformMeta[] = [
  {
    id: 'linkedin',
    name: 'LinkedIn',
    code: 'LI',
    description: 'Required for LinkedIn Easy Apply and authenticated job listings.',
    badgeClass: 'bg-sky-500/15 border-sky-500/30 text-sky-300',
  },
  {
    id: 'bestjobs',
    name: 'BestJobs',
    code: 'BJ',
    description: 'Required for direct BestJobs applications and saved profile sync.',
    badgeClass: 'bg-emerald-500/15 border-emerald-500/30 text-emerald-300',
  },
  {
    id: 'ejobs',
    name: 'eJobs',
    code: 'EJ',
    description: 'Required for direct eJobs.ro application flows.',
    badgeClass: 'bg-amber-500/15 border-amber-500/30 text-amber-300',
  },
  {
    id: 'google',
    name: 'Google Account',
    code: 'G',
    description: 'Enables Sign in with Google across supported ATS portals.',
    badgeClass: 'bg-rose-500/15 border-rose-500/30 text-rose-300',
  },
];

@Component({
  selector: 'app-accounts-view',
  standalone: true,
  imports: [CommonModule, IconComponent],
  template: `
    <div class="space-y-6">
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">
            Accounts &amp; Authentication
          </h1>
          <p class="text-xs text-slate-400 mt-1">
            Manage both your dashboard edge session and persistent job-board browser sessions.
          </p>
        </div>

        <button
          type="button"
          (click)="refreshAllAuth()"
          class="px-3 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition self-start sm:self-auto"
        >
          <app-icon name="refresh-cw" className="w-3.5 h-3.5"></app-icon>
          <span>Refresh Status</span>
        </button>
      </div>

      <!-- Layer 1: Dashboard Edge / Session Authentication -->
      <section class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
        <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-3">
          <div class="flex items-start gap-3">
            <div
              class="w-10 h-10 rounded-xl bg-slate-950 border border-slate-800 flex items-center justify-center text-emerald-400 shrink-0"
            >
              <app-icon name="shield-check" className="w-5 h-5"></app-icon>
            </div>
            <div>
              <h2 class="text-sm font-semibold text-slate-100">
                Dashboard Session &amp; Edge Auth
              </h2>
              <p class="text-xs text-slate-400 mt-0.5">
                Protects API mutations, live VNC takeover, and SSE streams. Sign-out synchronizes
                across all open tabs.
              </p>
            </div>
          </div>

          <span
            class="px-2.5 py-1 rounded-full text-xs font-semibold border self-start sm:self-center"
            [ngClass]="
              authSession.sessionState() === 'active'
                ? 'bg-emerald-950/60 border-emerald-700/70 text-emerald-300'
                : 'bg-amber-950/60 border-amber-700/70 text-amber-300'
            "
          >
            {{
              authSession.sessionState() === 'active' ? 'Authenticated' : authSession.sessionState()
            }}
          </span>
        </div>

        <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 text-xs">
          <div class="rounded-xl bg-slate-950/80 border border-slate-800 p-3">
            <div class="text-[11px] text-slate-400">Auth Mode</div>
            <div class="mt-1 font-semibold text-slate-100">{{ authSession.modeLabel() }}</div>
          </div>
          <div class="rounded-xl bg-slate-950/80 border border-slate-800 p-3">
            <div class="text-[11px] text-slate-400">Operator Identity</div>
            <div class="mt-1 font-semibold text-slate-100 truncate">
              {{ authSession.identityLabel() }}
            </div>
          </div>
          <div class="rounded-xl bg-slate-950/80 border border-slate-800 p-3">
            <div class="text-[11px] text-slate-400">Session Expiry</div>
            <div class="mt-1 font-mono text-slate-200">{{ expiryDisplay() }}</div>
          </div>
        </div>

        <div
          *ngIf="authSession.lastSyncNotice()"
          class="text-[11px] text-slate-400 bg-slate-950/60 border border-slate-800 rounded-xl px-3 py-2"
        >
          Multi-tab sync: {{ authSession.lastSyncNotice() }}
        </div>

        <div class="flex flex-wrap items-center gap-2 pt-1">
          <button
            type="button"
            (click)="authSession.reauthenticate('/accounts')"
            [disabled]="authSession.isReauthenticating()"
            class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-medium inline-flex items-center gap-1.5 transition disabled:opacity-50"
          >
            <app-icon name="log-in" className="w-3.5 h-3.5"></app-icon>
            <span>{{
              authSession.isReauthenticating() ? 'Verifying...' : 'Re-verify Session'
            }}</span>
          </button>

          <button
            type="button"
            (click)="signOutDashboard()"
            [disabled]="authSession.isSigningOut()"
            class="px-3.5 py-2 rounded-xl bg-rose-950/70 hover:bg-rose-900/80 border border-rose-800/70 text-rose-200 text-xs font-semibold inline-flex items-center gap-1.5 transition disabled:opacity-50"
          >
            <app-icon name="log-out" className="w-3.5 h-3.5"></app-icon>
            <span>{{
              authSession.isSigningOut() ? 'Signing Out...' : 'Sign Out of Dashboard'
            }}</span>
          </button>
        </div>
      </section>

      <!-- Layer 2: Job-Board & Site Browser Sessions -->
      <section class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
        <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-3">
          <div>
            <h2 class="text-sm font-semibold text-slate-100">Job-Board Browser Sessions</h2>
            <p class="text-xs text-slate-400 mt-0.5">
              Stored in
              <code class="font-mono text-slate-300 break-all">{{
                state.authStatus()?.profile_dir || '.browser_profile/'
              }}</code>
            </p>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <button
              type="button"
              (click)="state.syncDesktopChrome()"
              [disabled]="state.isSyncingAuth()"
              class="px-3.5 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition"
            >
              <app-icon
                name="refresh-cw"
                className="w-3.5 h-3.5"
                [class.animate-spin]="state.isSyncingAuth()"
              ></app-icon>
              <span>{{ state.isSyncingAuth() ? 'Syncing Chrome...' : 'Sync Desktop Chrome' }}</span>
            </button>

            <button
              type="button"
              (click)="state.logoutPlatform('all')"
              [disabled]="state.loggingOutPlatform() !== null"
              class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 border border-slate-700 text-rose-300 text-xs font-semibold inline-flex items-center gap-1.5 transition disabled:opacity-50"
            >
              <app-icon name="log-out" className="w-3.5 h-3.5"></app-icon>
              <span>
                {{ state.loggingOutPlatform() === 'all' ? 'Clearing All...' : 'Log Out All Sites' }}
              </span>
            </button>
          </div>
        </div>

        <!-- Inline Action Notice -->
        <div
          *ngIf="state.authActionNotice() as notice"
          role="status"
          class="rounded-xl border p-3 text-xs leading-relaxed"
          [ngClass]="{
            'bg-emerald-950/30 border-emerald-800/60 text-emerald-200': notice.type === 'success',
            'bg-amber-950/30 border-amber-700/60 text-amber-200': notice.type === 'warning',
            'bg-rose-950/30 border-rose-800/60 text-rose-200': notice.type === 'error',
            'bg-slate-950 border-slate-800 text-slate-200': notice.type === 'info',
          }"
        >
          {{ notice.message }}
        </div>

        <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
          <div
            *ngFor="let p of platforms"
            class="rounded-xl bg-slate-950/75 border border-slate-800 p-4 flex flex-col justify-between gap-4"
          >
            <div class="flex items-start justify-between gap-3">
              <div class="flex items-start gap-3 min-w-0">
                <div
                  class="w-9 h-9 rounded-xl border flex items-center justify-center font-bold text-xs shrink-0"
                  [ngClass]="p.badgeClass"
                >
                  {{ p.code }}
                </div>
                <div class="min-w-0">
                  <div class="flex items-center gap-2 flex-wrap">
                    <h3 class="text-sm font-semibold text-slate-100">{{ p.name }}</h3>
                    <span
                      class="px-2 py-0.5 rounded-full text-[10px] font-semibold border"
                      [ngClass]="
                        isConnected(p.id)
                          ? 'bg-emerald-950/70 border-emerald-700/70 text-emerald-300'
                          : 'bg-slate-900 border-slate-700 text-slate-400'
                      "
                    >
                      {{ isConnected(p.id) ? 'Connected' : 'Not Connected' }}
                    </span>
                  </div>
                  <p class="text-[11px] text-slate-400 mt-1">{{ p.description }}</p>
                </div>
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2 pt-2 border-t border-slate-800/70">
              <button
                type="button"
                (click)="state.launchPlatformLogin(p.id)"
                [disabled]="state.launchingPlatform() === p.id"
                class="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-medium inline-flex items-center gap-1.5 transition disabled:opacity-50"
              >
                <app-icon name="log-in" className="w-3.5 h-3.5"></app-icon>
                <span>{{
                  state.launchingPlatform() === p.id ? 'Requesting...' : 'Connect / Log In'
                }}</span>
              </button>

              <button
                type="button"
                (click)="state.logoutPlatform(p.id)"
                [disabled]="state.loggingOutPlatform() !== null"
                class="px-3 py-1.5 rounded-lg bg-slate-900 hover:bg-rose-950/60 border border-slate-800 hover:border-rose-800/60 text-slate-300 hover:text-rose-200 text-xs font-medium inline-flex items-center gap-1.5 transition disabled:opacity-50"
              >
                <app-icon name="log-out" className="w-3.5 h-3.5"></app-icon>
                <span>{{ state.loggingOutPlatform() === p.id ? 'Clearing...' : 'Log Out' }}</span>
              </button>

              <button
                type="button"
                (click)="openLiveView()"
                class="ml-auto text-[11px] text-sky-400 hover:underline"
              >
                Sign in via Live View
              </button>
            </div>
          </div>
        </div>

        <div
          class="rounded-xl bg-slate-950/60 border border-slate-800/80 p-3.5 text-[11px] text-slate-400 space-y-1"
        >
          <div class="font-semibold text-slate-300">Protected Runtime Login Guidance</div>
          <p>
            The web server never spawns unproxied Chromium directly. Use
            <strong class="text-slate-200">Sync Desktop Chrome</strong>, complete sign-in inside
            <strong class="text-slate-200">Live View</strong>, or run
            <code class="px-1.5 py-0.5 rounded bg-slate-900 text-slate-200 font-mono">
              job-applier auth login linkedin
            </code>
            from your local shell.
          </p>
        </div>
      </section>
    </div>
  `,
})
export class AccountsComponent implements OnInit {
  readonly state = inject(DashboardStateService);
  readonly authSession = inject(AuthSessionService);
  private router = inject(Router);

  readonly platforms = SITE_PLATFORMS;

  ngOnInit(): void {
    this.refreshAllAuth();
  }

  refreshAllAuth(): void {
    this.authSession.refreshSession(false);
    this.state.fetchAuthStatus().subscribe();
  }

  isConnected(platformId: string): boolean {
    return this.state.authStatus()?.platforms?.[platformId]?.status === 'logged_in';
  }

  expiryDisplay(): string {
    const s = this.authSession.session();
    if (!s) return 'Checking...';
    if (!s.expires_at) return 'No expiry (local)';
    const mins = Math.max(0, Math.floor((s.expires_in ?? 0) / 60));
    return `${mins} min remaining`;
  }

  signOutDashboard(): void {
    this.authSession.signOut(
      () => this.state.showToast('Signed out of dashboard session.', 'info'),
      (msg) => this.state.showToast(msg, 'error'),
    );
  }

  openLiveView(): void {
    void this.router.navigate(['/live-view']);
  }
}
