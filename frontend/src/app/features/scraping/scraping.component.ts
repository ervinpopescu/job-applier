import { CommonModule } from '@angular/common';
import { Component, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Router } from '@angular/router';
import { IconComponent } from '../../components/icon.component';
import { DashboardStateService } from '../../services/dashboard-state.service';

interface ScrapeSourceMeta {
  id: string;
  label: string;
  group: 'Boards' | 'ATS' | 'Regional';
  requiresAuth?: boolean;
}

const SCRAPE_SOURCES: ScrapeSourceMeta[] = [
  { id: 'linkedin', label: 'LinkedIn', group: 'Boards', requiresAuth: true },
  { id: 'indeed', label: 'Indeed', group: 'Boards' },
  { id: 'google', label: 'Google Jobs', group: 'Boards' },
  { id: 'jooble', label: 'Jooble', group: 'Boards' },
  { id: 'remote', label: 'RemoteOK / Remote', group: 'Boards' },
  { id: 'greenhouse', label: 'Greenhouse', group: 'ATS' },
  { id: 'lever', label: 'Lever', group: 'ATS' },
  { id: 'bestjobs', label: 'BestJobs', group: 'Regional', requiresAuth: true },
  { id: 'ejobs', label: 'eJobs', group: 'Regional', requiresAuth: true },
  { id: 'hipo', label: 'Hipo', group: 'Regional' },
  { id: 'undelucram', label: 'Undelucram', group: 'Regional' },
];

@Component({
  selector: 'app-scraping-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-6">
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">Scraping Pipeline</h1>
          <p class="text-xs text-slate-400 mt-1">
            Configure job sources, validate geographic scope, and trigger discovery runs with live
            feedback.
          </p>
        </div>
        <div class="flex items-center gap-2">
          <span
            class="px-2.5 py-1 rounded-full text-xs font-medium border inline-flex items-center gap-1.5"
            [ngClass]="
              state.pipelineStatus()?.is_running
                ? 'bg-sky-950/60 border-sky-700/70 text-sky-300'
                : state.pipelineStatus()?.status === 'failed'
                  ? 'bg-rose-950/60 border-rose-800/70 text-rose-300'
                  : 'bg-slate-900 border-slate-800 text-slate-300'
            "
          >
            <span
              class="w-2 h-2 rounded-full"
              [ngClass]="
                state.pipelineStatus()?.is_running
                  ? 'bg-sky-400 animate-pulse'
                  : state.pipelineStatus()?.status === 'failed'
                    ? 'bg-rose-400'
                    : 'bg-emerald-400'
              "
            ></span>
            <span>{{ statusText() }}</span>
          </span>
          <button
            type="button"
            (click)="openConsole()"
            class="px-3 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="terminal" className="w-3.5 h-3.5 text-slate-400"></app-icon>
            <span>View Console</span>
          </button>
        </div>
      </div>

      <!-- Active Run Feedback / Error Banner -->
      <div
        *ngIf="state.pipelineStatus()?.is_running"
        class="rounded-2xl bg-sky-950/30 border border-sky-700/50 p-4 flex flex-col sm:flex-row sm:items-center justify-between gap-3"
      >
        <div class="flex items-start gap-3">
          <app-icon
            name="refresh-cw"
            className="w-4 h-4 text-sky-400 animate-spin mt-0.5"
          ></app-icon>
          <div>
            <div class="text-xs font-semibold text-sky-200">Scraping pipeline in progress</div>
            <p class="text-xs text-slate-300 mt-0.5">
              Started at {{ state.pipelineStatus()?.started_at || 'just now' }} -
              {{ recentPipelineLog() }}
            </p>
          </div>
        </div>
        <button
          type="button"
          (click)="openConsole()"
          class="px-3 py-1.5 rounded-xl bg-sky-600/20 hover:bg-sky-600/30 border border-sky-500/40 text-sky-200 text-xs font-semibold transition shrink-0"
        >
          Follow Live Logs
        </button>
      </div>

      <div
        *ngIf="!state.pipelineStatus()?.is_running && state.pipelineStatus()?.error"
        class="rounded-2xl bg-rose-950/30 border border-rose-800/60 p-4 flex items-start gap-3"
        role="alert"
      >
        <app-icon name="alert-circle" className="w-4 h-4 text-rose-400 mt-0.5 shrink-0"></app-icon>
        <div class="min-w-0">
          <div class="text-xs font-semibold text-rose-200">Last pipeline run failed</div>
          <p class="text-xs text-rose-300/90 mt-0.5 break-words">
            {{ state.pipelineStatus()?.error }}
          </p>
        </div>
      </div>

      <div class="grid grid-cols-1 xl:grid-cols-3 gap-6">
        <!-- Main Configuration Form -->
        <div
          class="xl:col-span-2 rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-5"
        >
          <div>
            <h2 class="text-sm font-semibold text-slate-100">Search &amp; Targeting</h2>
            <p class="text-xs text-slate-400 mt-0.5">
              Provide one or more role queries and locations. Invalid inputs are blocked before
              launch.
            </p>
          </div>

          <div class="space-y-4">
            <div>
              <label for="scrape-terms" class="block text-xs font-medium text-slate-300 mb-1.5">
                Target Roles <span class="text-slate-400">(comma-separated, required)</span>
              </label>
              <input
                id="scrape-terms"
                type="text"
                [ngModel]="terms()"
                (ngModelChange)="terms.set($event)"
                placeholder="Cloud Architect, DevOps Engineer, Platform Engineer"
                class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-xs text-slate-100 focus:outline-none transition"
                [ngClass]="
                  termsError()
                    ? 'border-rose-600 focus:border-rose-500'
                    : 'border-slate-800 focus:border-emerald-500'
                "
              />
              <p *ngIf="termsError()" class="text-[11px] text-rose-400 mt-1">{{ termsError() }}</p>
            </div>

            <div class="grid grid-cols-1 sm:grid-cols-3 gap-4">
              <div class="sm:col-span-2">
                <label
                  for="scrape-locations"
                  class="block text-xs font-medium text-slate-300 mb-1.5"
                >
                  Locations <span class="text-slate-400">(comma-separated)</span>
                </label>
                <input
                  id="scrape-locations"
                  type="text"
                  [ngModel]="locations()"
                  (ngModelChange)="locations.set($event)"
                  placeholder="Bucharest, London, Remote"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>
              <div>
                <label for="scrape-limit" class="block text-xs font-medium text-slate-300 mb-1.5">
                  Results / Term <span class="text-slate-400">(1-100)</span>
                </label>
                <input
                  id="scrape-limit"
                  type="number"
                  min="1"
                  max="100"
                  [ngModel]="limit()"
                  (ngModelChange)="limit.set(+$event)"
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-xs text-slate-100 tabular-nums focus:outline-none"
                  [ngClass]="
                    limitError()
                      ? 'border-rose-600 focus:border-rose-500'
                      : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="limitError()" class="text-[11px] text-rose-400 mt-1">
                  {{ limitError() }}
                </p>
              </div>
            </div>

            <div class="grid grid-cols-1 sm:grid-cols-3 gap-4 pt-3 border-t border-slate-800/80">
              <div>
                <label for="scrape-region" class="block text-xs font-medium text-slate-300 mb-1.5">
                  Region Scope
                </label>
                <select
                  id="scrape-region"
                  [ngModel]="region()"
                  (ngModelChange)="region.set($event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:outline-none focus:border-emerald-500"
                >
                  <option value="EMEA">EMEA &amp; Global Remote</option>
                  <option value="EUROPE">Europe &amp; UK</option>
                  <option value="ROMANIA">Romania Only</option>
                  <option value="USA">US &amp; Canada</option>
                  <option value="GLOBAL">Worldwide / Any</option>
                  <option value="CUSTOM">Custom Countries</option>
                </select>
              </div>
              <div class="sm:col-span-2">
                <label
                  for="scrape-countries"
                  class="block text-xs font-medium text-slate-300 mb-1.5"
                >
                  Country Allowlist <span class="text-slate-400">(optional)</span>
                </label>
                <input
                  id="scrape-countries"
                  type="text"
                  [ngModel]="countries()"
                  (ngModelChange)="countries.set($event)"
                  placeholder="Romania, Germany, United Kingdom, Netherlands"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 placeholder:text-slate-600 focus:outline-none focus:border-emerald-500"
                />
              </div>
            </div>

            <!-- Sources Grid -->
            <div class="pt-3 border-t border-slate-800/80 space-y-3">
              <div class="flex items-center justify-between">
                <div>
                  <span class="text-xs font-medium text-slate-200">
                    Sources ({{ selectedSites().length }} / {{ sources.length }} selected)
                  </span>
                  <p *ngIf="sitesError()" class="text-[11px] text-rose-400 mt-0.5">
                    {{ sitesError() }}
                  </p>
                </div>
                <div class="flex items-center gap-2 text-[11px]">
                  <button
                    type="button"
                    (click)="selectAllSources()"
                    class="text-slate-400 hover:text-slate-100 transition"
                  >
                    Select all
                  </button>
                  <span class="text-slate-700">|</span>
                  <button
                    type="button"
                    (click)="clearSources()"
                    class="text-slate-400 hover:text-slate-100 transition"
                  >
                    Clear
                  </button>
                </div>
              </div>

              <div class="grid grid-cols-2 sm:grid-cols-3 gap-2">
                <button
                  *ngFor="let src of sources"
                  type="button"
                  (click)="toggleSource(src.id)"
                  [attr.aria-pressed]="selectedSites().includes(src.id)"
                  class="p-2.5 rounded-xl border text-left transition flex items-center justify-between gap-2"
                  [ngClass]="
                    selectedSites().includes(src.id)
                      ? 'bg-emerald-950/30 border-emerald-600/60 text-slate-100'
                      : 'bg-slate-950/70 border-slate-800 text-slate-400 hover:border-slate-700 hover:text-slate-200'
                  "
                >
                  <div class="min-w-0">
                    <div class="text-xs font-medium truncate">{{ src.label }}</div>
                    <div class="text-[10px] text-slate-400">{{ src.group }}</div>
                  </div>
                  <span
                    *ngIf="src.requiresAuth"
                    class="w-2 h-2 rounded-full shrink-0"
                    [ngClass]="isPlatformConnected(src.id) ? 'bg-emerald-400' : 'bg-amber-400'"
                    [title]="
                      isPlatformConnected(src.id)
                        ? 'Authenticated session available'
                        : 'Session not connected (optional for public listings)'
                    "
                  ></span>
                </button>
              </div>
            </div>

            <!-- Options & Submit -->
            <div
              class="pt-3 border-t border-slate-800/80 flex flex-col sm:flex-row sm:items-center justify-between gap-4"
            >
              <label class="inline-flex items-center gap-2 text-xs text-slate-300 cursor-pointer">
                <input
                  type="checkbox"
                  [ngModel]="remoteOnly()"
                  (ngModelChange)="remoteOnly.set($event)"
                  class="rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0"
                />
                <span>Remote roles only</span>
              </label>

              <button
                type="button"
                (click)="submitRun()"
                [disabled]="!canStart()"
                class="px-5 py-2.5 rounded-xl bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 disabled:cursor-not-allowed text-white text-xs font-semibold inline-flex items-center justify-center gap-2 transition shadow-sm"
              >
                <app-icon
                  [name]="state.pipelineStatus()?.is_running ? 'refresh-cw' : 'play-circle'"
                  className="w-4 h-4"
                  [class.animate-spin]="state.pipelineStatus()?.is_running"
                ></app-icon>
                <span>
                  {{
                    state.pipelineStatus()?.is_running
                      ? 'Pipeline Running...'
                      : 'Start Scraping Run'
                  }}
                </span>
              </button>
            </div>
          </div>
        </div>

        <!-- Run History & Auth Readiness -->
        <div class="space-y-4">
          <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4 space-y-3">
            <div class="flex items-center justify-between">
              <h2 class="text-xs font-semibold uppercase tracking-wider text-slate-400">
                Source Auth Readiness
              </h2>
              <button
                type="button"
                (click)="goToAccounts()"
                class="text-[11px] text-emerald-400 hover:underline"
              >
                Manage Accounts
              </button>
            </div>
            <div class="space-y-2 text-xs">
              <div
                *ngFor="let p of ['linkedin', 'bestjobs', 'ejobs', 'google']"
                class="flex items-center justify-between py-1.5 px-2.5 rounded-xl bg-slate-950/70 border border-slate-800/80"
              >
                <span class="capitalize text-slate-200 font-medium">{{ p }}</span>
                <span
                  class="text-[11px] font-medium"
                  [ngClass]="isPlatformConnected(p) ? 'text-emerald-400' : 'text-slate-400'"
                >
                  {{ isPlatformConnected(p) ? 'Connected' : 'Not connected' }}
                </span>
              </div>
            </div>
          </div>

          <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4 space-y-3">
            <h2 class="text-xs font-semibold uppercase tracking-wider text-slate-400">
              Recent Run History
            </h2>

            <div
              *ngIf="state.scrapeHistory().length === 0"
              class="rounded-xl bg-slate-950/60 border border-dashed border-slate-800 p-5 text-center text-xs text-slate-400"
            >
              No runs triggered in this session yet. Configure your sources and start a run.
            </div>

            <div *ngIf="state.scrapeHistory().length > 0" class="space-y-2">
              <div
                *ngFor="let run of state.scrapeHistory()"
                class="rounded-xl bg-slate-950/70 border border-slate-800/80 p-3 space-y-1.5"
              >
                <div class="flex items-center justify-between gap-2">
                  <span class="text-[11px] font-mono text-slate-400">{{ run.startedAt }}</span>
                  <span
                    class="px-2 py-0.5 rounded-full text-[10px] font-semibold"
                    [ngClass]="{
                      'bg-sky-950 text-sky-300 border border-sky-800': run.status === 'running',
                      'bg-emerald-950 text-emerald-300 border border-emerald-800':
                        run.status === 'completed',
                      'bg-rose-950 text-rose-300 border border-rose-800': run.status === 'failed',
                    }"
                  >
                    {{ run.status }}
                  </span>
                </div>
                <div class="text-xs text-slate-200 font-medium truncate">
                  {{ run.terms.join(', ') }}
                </div>
                <div class="text-[11px] text-slate-400">
                  {{ run.sites.length }} sources - {{ run.region }}
                </div>
                <div class="text-[11px] text-slate-400 break-words">{{ run.message }}</div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  `,
})
export class ScrapingComponent {
  readonly state = inject(DashboardStateService);
  private router = inject(Router);

  readonly sources = SCRAPE_SOURCES;

  terms = signal('Cloud Architect, DevOps Engineer, SRE');
  locations = signal('Bucharest');
  limit = signal(20);
  region = signal('EMEA');
  countries = signal('');
  remoteOnly = signal(false);
  selectedSites = signal<string[]>(['linkedin', 'indeed', 'greenhouse', 'lever', 'remote']);

  parsedTerms = computed(() =>
    this.terms()
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean),
  );

  termsError = computed(() =>
    this.parsedTerms().length === 0 ? 'Enter at least one job role to search.' : null,
  );

  limitError = computed(() => {
    const val = this.limit();
    if (!Number.isFinite(val) || val < 1 || val > 100) {
      return 'Must be between 1 and 100.';
    }
    return null;
  });

  sitesError = computed(() =>
    this.selectedSites().length === 0 ? 'Select at least one job source.' : null,
  );

  canStart = computed(
    () =>
      !this.state.pipelineStatus()?.is_running &&
      !this.termsError() &&
      !this.limitError() &&
      !this.sitesError(),
  );

  statusText = computed(() => {
    const p = this.state.pipelineStatus();
    if (p?.is_running) return 'Running';
    if (p?.status === 'failed') return 'Last run failed';
    if (p?.status === 'completed') return 'Completed';
    return 'Idle';
  });

  recentPipelineLog = computed(() => {
    const logs = this.state.pipelineStatus()?.logs ?? [];
    return logs.length > 0 ? logs[logs.length - 1].message : 'Waiting for scraper events...';
  });

  toggleSource(id: string): void {
    this.selectedSites.update((list) =>
      list.includes(id) ? list.filter((s) => s !== id) : [...list, id],
    );
  }

  selectAllSources(): void {
    this.selectedSites.set(this.sources.map((s) => s.id));
  }

  clearSources(): void {
    this.selectedSites.set([]);
  }

  isPlatformConnected(platform: string): boolean {
    return this.state.authStatus()?.platforms?.[platform]?.status === 'logged_in';
  }

  submitRun(): void {
    if (!this.canStart()) return;
    const locations = this.locations()
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    const countries = this.countries()
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);

    this.state.startScrapePipeline(
      {
        terms: this.parsedTerms(),
        locations: locations.length > 0 ? locations : ['Remote'],
        limit: Math.round(this.limit()),
        sites: this.selectedSites(),
        is_remote: this.remoteOnly(),
        region: this.region(),
        countries,
        auto_apply: false,
      },
      () => this.openConsole(),
    );
  }

  openConsole(): void {
    void this.router.navigate(['/console']);
  }

  goToAccounts(): void {
    void this.router.navigate(['/accounts']);
  }
}
