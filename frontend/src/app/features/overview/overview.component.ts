import { CommonModule } from '@angular/common';
import { Component, computed, inject } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Router } from '@angular/router';
import { IconComponent } from '../../components/icon.component';
import type { ApplicationItem } from '../../models/types';
import { DashboardStateService, type AppFilterKey } from '../../services/dashboard-state.service';

@Component({
  selector: 'app-overview-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-6">
      <!-- Page Header & Primary Controls -->
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">
            Overview &amp; Pipeline
          </h1>
          <p class="text-xs text-slate-400 mt-1">
            Review tailored packages, trigger offline fill previews, and manage the automation
            queue.
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            (click)="state.refreshAll()"
            [disabled]="state.isRefreshing()"
            class="px-3 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon
              name="refresh-cw"
              className="w-3.5 h-3.5"
              [class.animate-spin]="state.isRefreshing()"
            ></app-icon>
            <span>Refresh</span>
          </button>
          <button
            type="button"
            (click)="openLiveView()"
            class="px-3 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="monitor" className="w-3.5 h-3.5 text-sky-400"></app-icon>
            <span>Live View</span>
          </button>
          <button
            type="button"
            (click)="state.batchApply(5, 'assisted')"
            class="px-3.5 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition shadow-sm"
          >
            <app-icon name="zap" className="w-3.5 h-3.5"></app-icon>
            <span>
              {{
                state.selectedAppCount() > 0
                  ? 'Queue Selected (' + state.selectedAppCount() + ')'
                  : 'Batch Queue (5)'
              }}
            </span>
          </button>
        </div>
      </div>

      <!-- Compact Operational Strip -->
      <div class="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <div class="rounded-2xl bg-slate-900/90 border border-slate-800/90 p-4">
          <div class="text-[11px] font-medium text-slate-400">Queued / Ready</div>
          <div class="mt-1.5 text-2xl font-semibold text-slate-50 tabular-nums">
            {{ state.appCounts().queued | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{ state.stats()?.queue?.active_jobs ?? 0 }} active worker jobs
          </div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800/90 p-4">
          <div class="text-[11px] font-medium text-slate-400">Pending Review</div>
          <div class="mt-1.5 text-2xl font-semibold text-slate-50 tabular-nums">
            {{ state.appCounts().pending | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">Tailored artifacts ready</div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800/90 p-4">
          <div class="text-[11px] font-medium text-slate-400">Applied</div>
          <div class="mt-1.5 text-2xl font-semibold text-emerald-400 tabular-nums">
            {{ state.overviewAppliedCount() | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{ state.trackerSummary().total | number }} tracked total
          </div>
        </div>

        <div
          class="rounded-2xl bg-slate-900/90 border p-4"
          [ngClass]="
            state.appCounts().action_required > 0
              ? 'border-amber-500/50 bg-amber-950/20'
              : 'border-slate-800/90'
          "
        >
          <div class="text-[11px] font-medium text-slate-400">Action Required</div>
          <div
            class="mt-1.5 text-2xl font-semibold tabular-nums"
            [ngClass]="state.appCounts().action_required > 0 ? 'text-amber-400' : 'text-slate-50'"
          >
            {{ state.appCounts().action_required | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">{{ state.appCounts().failed }} failed</div>
        </div>
      </div>

      <!-- Worker Runtime Controls Bar -->
      <div
        *ngIf="!state.isAutomationBannerVisible()"
        class="rounded-2xl bg-slate-900/80 border border-slate-800/90 px-4 py-3 flex flex-wrap items-center justify-between gap-3"
      >
        <div class="flex items-center gap-3 min-w-0">
          <span
            class="w-2.5 h-2.5 rounded-full shrink-0"
            [ngClass]="{
              'bg-emerald-400': state.systemHealthStatus() === 'healthy',
              'bg-sky-400 animate-pulse': state.systemHealthStatus() === 'running',
              'bg-amber-400':
                state.systemHealthStatus() === 'paused' ||
                state.systemHealthStatus() === 'degraded',
              'bg-rose-500':
                state.systemHealthStatus() === 'stopped' ||
                state.systemHealthStatus() === 'auth_blocked',
            }"
          ></span>
          <div class="min-w-0">
            <div class="text-xs font-semibold text-slate-100">
              {{ state.systemHealthLabel() }}
              <span *ngIf="state.automationStatus()?.company" class="font-normal text-slate-400">
                - {{ state.automationStatus()?.company }} ({{
                  state.automationStatus()?.step || 'running'
                }})
              </span>
            </div>
            <div class="text-[11px] text-slate-400 truncate">
              {{
                state.automationStatus()?.message ||
                  'Offline Fill Preview mode active. Live submission remains manual/fail-closed.'
              }}
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <button
            *ngIf="!state.notifService.isPaused() && !state.notifService.isStopped()"
            type="button"
            (click)="state.pauseAutomation()"
            class="px-2.5 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="pause" className="w-3 h-3"></app-icon>
            <span>Pause</span>
          </button>
          <button
            *ngIf="state.notifService.isPaused() && !state.notifService.isStopped()"
            type="button"
            (click)="state.resumeAutomation()"
            [disabled]="state.isResumingAutomation()"
            class="px-2.5 py-1.5 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition disabled:opacity-50"
          >
            <app-icon name="play" className="w-3 h-3"></app-icon>
            <span>Resume</span>
          </button>
          <button
            type="button"
            (click)="state.clearAutomationState()"
            [disabled]="state.isClearingAutomation()"
            class="px-2.5 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-300 text-xs font-medium transition disabled:opacity-50"
          >
            Reset State
          </button>
          <button
            *ngIf="!state.notifService.isStopped()"
            type="button"
            (click)="state.stopAutomation()"
            [disabled]="state.isStoppingAutomation()"
            class="px-2.5 py-1.5 rounded-lg bg-rose-950/70 hover:bg-rose-900/80 border border-rose-800/70 text-rose-200 text-xs font-medium inline-flex items-center gap-1.5 transition disabled:opacity-50"
          >
            <app-icon name="square" className="w-3 h-3"></app-icon>
            <span>Emergency Stop</span>
          </button>
        </div>
      </div>

      <!-- Filter Pills + Search + Queue Hygiene -->
      <div class="flex flex-col lg:flex-row lg:items-center justify-between gap-3">
        <div
          class="flex flex-wrap items-center gap-1.5"
          role="tablist"
          aria-label="Application filters"
        >
          <button
            *ngFor="let tab of filterTabs"
            type="button"
            role="tab"
            [attr.aria-selected]="state.appFilter() === tab.key"
            (click)="state.setAppFilter(tab.key)"
            class="px-3 py-1.5 rounded-xl text-xs font-medium transition inline-flex items-center gap-1.5 border"
            [ngClass]="
              state.appFilter() === tab.key
                ? 'bg-slate-100 text-slate-950 border-slate-100'
                : 'bg-slate-900/80 text-slate-300 border-slate-800 hover:border-slate-700 hover:text-white'
            "
          >
            <span>{{ tab.label }}</span>
            <span
              class="px-1.5 py-0.5 rounded-md text-[10px] tabular-nums"
              [ngClass]="
                state.appFilter() === tab.key
                  ? 'bg-slate-950/15 text-slate-900'
                  : 'bg-slate-800 text-slate-400'
              "
            >
              {{ countFor(tab.key) }}
            </span>
          </button>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <div class="relative flex-1 sm:flex-initial">
            <app-icon
              name="search"
              className="w-3.5 h-3.5 text-slate-400 absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none"
            ></app-icon>
            <input
              type="search"
              [ngModel]="state.searchQuery()"
              (ngModelChange)="onSearchChange($event)"
              placeholder="Search company or role..."
              aria-label="Search applications"
              class="w-full sm:w-56 pl-8 pr-3 py-1.5 rounded-xl bg-slate-900 border border-slate-800 text-xs text-slate-100 placeholder:text-slate-400 focus:outline-none focus:border-slate-600"
            />
          </div>
          <button
            type="button"
            (click)="state.selectAllApplications()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
          >
            Select All
          </button>
          <button
            *ngIf="state.selectedAppCount() > 0"
            type="button"
            (click)="state.clearAppSelection()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
          >
            Clear Selection
          </button>
          <button
            type="button"
            (click)="state.queueAllPending()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
          >
            Queue All Pending
          </button>
          <button
            type="button"
            (click)="state.pruneDuplicates()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
            title="Remove duplicate application folders"
          >
            Prune Dupes
          </button>
          <button
            type="button"
            (click)="state.pruneInactive()"
            [disabled]="state.isPruningInactive()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition disabled:opacity-50"
            title="Prune expired or closed job listings"
          >
            {{ state.isPruningInactive() ? 'Pruning...' : 'Prune Inactive' }}
          </button>
          <button
            type="button"
            (click)="state.pruneNonEmea('EMEA')"
            [disabled]="state.isPruningRegion()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition disabled:opacity-50"
            title="Prune jobs outside EMEA"
          >
            {{ state.isPruningRegion() ? 'Filtering...' : 'Prune Non-EMEA' }}
          </button>
          <button
            type="button"
            (click)="state.clearFailed()"
            class="px-2.5 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
            title="Clear failed queue entries"
          >
            Clear Failed
          </button>
        </div>
      </div>

      <!-- Loading Skeleton -->
      <div
        *ngIf="state.isLoadingApps() && state.applications().length === 0"
        class="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-4"
      >
        <div
          *ngFor="let idx of [1, 2, 3, 4, 5, 6]"
          class="rounded-2xl bg-slate-900/60 border border-slate-800/80 p-4 h-44 animate-pulse"
        >
          <div class="h-4 w-2/5 bg-slate-800 rounded mb-3"></div>
          <div class="h-3 w-3/4 bg-slate-800/70 rounded mb-6"></div>
          <div class="h-8 w-full bg-slate-800/50 rounded-xl mt-auto"></div>
        </div>
      </div>

      <!-- Error State (do not misreport failed load as empty) -->
      <div
        *ngIf="state.resourceStates().applications.error && state.applications().length === 0"
        role="alert"
        class="rounded-2xl bg-rose-950/30 border border-rose-800/60 p-8 text-center"
      >
        <app-icon name="alert-circle" className="w-9 h-9 text-rose-400 mx-auto mb-2"></app-icon>
        <h3 class="text-sm font-semibold text-rose-200">Unable to load applications</h3>
        <p class="text-xs text-rose-300/90 mt-1 max-w-md mx-auto">
          {{ state.resourceStates().applications.error?.message || 'Server request failed.' }}
        </p>
        <button
          type="button"
          (click)="state.retryFailedResources()"
          class="mt-4 px-4 py-2 rounded-xl bg-rose-600 hover:bg-rose-500 text-white text-xs font-semibold transition"
        >
          Retry
        </button>
      </div>

      <!-- Empty State -->
      <div
        *ngIf="
          !state.isLoadingApps() &&
          !state.resourceStates().applications.error &&
          state.applications().length === 0
        "
        class="rounded-2xl bg-slate-900/60 border border-dashed border-slate-800 p-10 text-center"
      >
        <app-icon name="inbox" className="w-10 h-10 text-slate-600 mx-auto mb-3"></app-icon>
        <h3 class="text-sm font-semibold text-slate-200">No applications in this view</h3>
        <p class="text-xs text-slate-400 mt-1 max-w-md mx-auto">
          {{
            state.searchQuery()
              ? 'No matches for "' +
                state.searchQuery() +
                '". Clear your search or switch status filters.'
              : 'Run the Scraping pipeline to discover new roles and generate tailored resume packages.'
          }}
        </p>
        <div class="mt-4 flex items-center justify-center gap-2">
          <button
            *ngIf="state.searchQuery()"
            type="button"
            (click)="onSearchChange('')"
            class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition"
          >
            Clear Search
          </button>
          <button
            type="button"
            (click)="goToScraping()"
            class="px-3.5 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold transition"
          >
            Open Scraping Pipeline
          </button>
        </div>
      </div>

      <!-- Application Cards Grid -->
      <div
        *ngIf="state.applications().length > 0"
        class="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-4"
      >
        <article
          *ngFor="let app of state.applications(); trackBy: trackByAppId"
          class="rounded-2xl bg-slate-900/90 border p-4 flex flex-col justify-between gap-4 transition hover:border-slate-700"
          [ngClass]="
            isSelected(app.id)
              ? 'border-emerald-500/60 ring-1 ring-emerald-500/20'
              : 'border-slate-800/90'
          "
        >
          <div class="space-y-2.5">
            <div class="flex items-start justify-between gap-2">
              <label class="flex items-start gap-2.5 min-w-0 cursor-pointer">
                <input
                  type="checkbox"
                  [checked]="isSelected(app.id)"
                  [disabled]="!state.canBatchQueue(app)"
                  (change)="toggleSelection(app.id)"
                  [attr.aria-label]="'Select ' + app.company"
                  class="mt-0.5 rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0 disabled:opacity-40"
                />
                <div class="min-w-0">
                  <h3 class="text-sm font-semibold text-slate-50 truncate">
                    {{ app.company || 'Unknown Company' }}
                  </h3>
                  <p class="text-xs text-slate-400 line-clamp-2">
                    {{ app.title || 'Untitled Role' }}
                  </p>
                  <a
                    *ngIf="app.job_url"
                    [href]="app.job_url"
                    target="_blank"
                    rel="noopener noreferrer"
                    class="inline-flex items-center gap-1 text-[11px] text-sky-400 hover:underline mt-0.5"
                  >
                    <span>Open posting</span>
                    <app-icon name="external-link" className="w-3 h-3"></app-icon>
                  </a>
                </div>
              </label>
              <span
                class="px-2 py-0.5 rounded-full text-[10px] font-semibold shrink-0"
                [ngClass]="state.getPlatformBadgeClass(app.platform)"
              >
                {{ app.platform || 'ATS' }}
              </span>
            </div>

            <div class="flex flex-wrap items-center gap-1.5 text-[11px]">
              <span
                class="px-2 py-0.5 rounded-md font-medium border"
                [ngClass]="statusPillClass(app)"
              >
                {{ statusLabel(app) }}
              </span>
              <span
                *ngIf="app.cv_filename"
                class="px-2 py-0.5 rounded-md bg-slate-950 border border-slate-800 text-slate-400 truncate max-w-[12rem]"
              >
                {{ app.cv_filename }}
              </span>
            </div>

            <p
              *ngIf="app.error_message"
              class="text-[11px] text-rose-300 bg-rose-950/30 border border-rose-900/50 rounded-lg px-2.5 py-1.5 line-clamp-2"
            >
              {{ app.error_message }}
            </p>
          </div>

          <div
            class="pt-3 border-t border-slate-800/80 flex flex-wrap items-center justify-between gap-2"
          >
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                (click)="state.openReviewModal(app.id, app.job_id)"
                class="px-2.5 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-medium transition"
              >
                Review
              </button>
              <button
                *ngIf="state.canResolveJob(app.job_id, app.job_state || app.automation_state)"
                type="button"
                (click)="state.openResolveModal(app.job_id!)"
                class="px-2.5 py-1.5 rounded-lg bg-amber-500 hover:bg-amber-400 text-slate-950 text-xs font-semibold transition"
              >
                Resolve
              </button>
              <button
                *ngIf="
                  isActionRequired(app) &&
                  state.canTakeoverJob(app.job_id, app.job_state || app.automation_state)
                "
                type="button"
                (click)="openLiveView(app.job_id!)"
                class="px-2.5 py-1.5 rounded-lg bg-amber-500/20 hover:bg-amber-500/30 border border-amber-500/40 text-amber-200 text-xs font-semibold transition"
              >
                Takeover
              </button>
              <button
                *ngIf="
                  isActionRequired(app) &&
                  state.canSkipJob(app.job_id, app.job_state || app.automation_state)
                "
                type="button"
                (click)="state.skipJob(app.job_id!)"
                class="px-2.5 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition"
              >
                Skip
              </button>
              <button
                *ngIf="isCancellable(app)"
                type="button"
                (click)="state.cancelJob(app.job_id!)"
                class="px-2.5 py-1.5 rounded-lg bg-rose-950/60 hover:bg-rose-900/70 border border-rose-800/60 text-rose-200 text-xs font-medium transition"
              >
                Cancel
              </button>
              <button
                *ngIf="
                  !isActionRequired(app) &&
                  !isCancellable(app) &&
                  app.status !== 'applied' &&
                  !state.isFolderOnly(app)
                "
                type="button"
                (click)="state.applyForJob(app.id, 'assisted')"
                class="px-2.5 py-1.5 rounded-lg bg-emerald-600/20 hover:bg-emerald-600/30 border border-emerald-500/30 text-emerald-300 text-xs font-semibold transition"
              >
                Queue
              </button>
            </div>

            <div class="flex items-center gap-1">
              <button
                *ngIf="app.status !== 'applied' && !state.isFolderOnly(app)"
                type="button"
                (click)="state.markDone(app)"
                class="p-1.5 rounded-lg text-slate-400 hover:text-emerald-300 hover:bg-slate-800 transition"
                title="Mark applied"
                aria-label="Mark applied"
              >
                <app-icon name="check" className="w-3.5 h-3.5"></app-icon>
              </button>
              <button
                *ngIf="app.folder_name"
                type="button"
                (click)="state.openDiagnostics(app.id)"
                class="p-1.5 rounded-lg text-slate-400 hover:text-slate-100 hover:bg-slate-800 transition"
                title="Inspect diagnostics"
                aria-label="Inspect diagnostics"
              >
                <app-icon name="activity" className="w-3.5 h-3.5"></app-icon>
              </button>
              <button
                *ngIf="!state.isFolderOnly(app)"
                type="button"
                (click)="state.deleteApp(app.id)"
                class="p-1.5 rounded-lg text-slate-400 hover:text-rose-400 hover:bg-slate-800 transition"
                title="Remove application"
                aria-label="Remove application"
              >
                <app-icon name="trash-2" className="w-3.5 h-3.5"></app-icon>
              </button>
            </div>
          </div>
        </article>
      </div>

      <!-- Pagination -->
      <div
        *ngIf="state.hasMoreApplications()"
        class="flex items-center justify-between pt-2 text-xs text-slate-400"
      >
        <span class="tabular-nums">
          Showing {{ state.applications().length | number }} of
          {{ state.applicationsTotal() | number }}
        </span>
        <button
          type="button"
          (click)="state.loadMoreApplications()"
          [disabled]="!state.canLoadMoreApplications()"
          class="px-4 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-semibold transition disabled:opacity-50"
        >
          {{ state.isLoadingMoreApps() ? 'Loading...' : 'Load More' }}
        </button>
      </div>
    </div>
  `,
})
export class OverviewComponent {
  readonly state = inject(DashboardStateService);
  private router = inject(Router);
  private searchTimer: ReturnType<typeof setTimeout> | null = null;

  readonly filterTabs: { key: AppFilterKey; label: string }[] = [
    { key: 'all', label: 'All' },
    { key: 'queued', label: 'Queued' },
    { key: 'action_required', label: 'Action Required' },
    { key: 'pending', label: 'Pending' },
    { key: 'applied', label: 'Applied' },
    { key: 'skipped', label: 'Skipped' },
    { key: 'failed', label: 'Failed' },
  ];

  countFor(key: AppFilterKey): number {
    return this.state.appCounts()[key] ?? 0;
  }

  trackByAppId(_index: number, item: ApplicationItem): string {
    return item.id;
  }

  isSelected(id: string): boolean {
    return this.state.selectedAppIds().has(id);
  }

  toggleSelection(id: string): void {
    if (this.state.isFolderOnlyId(id)) return;
    this.state.selectedAppIds.update((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  onSearchChange(query: string): void {
    this.state.searchQuery.set(query);
    if (this.searchTimer) clearTimeout(this.searchTimer);
    this.searchTimer = setTimeout(() => {
      this.state.loadApplications();
    }, 220);
  }

  isActionRequired(app: ApplicationItem): boolean {
    const js = (app.job_state || app.automation_state || app.status || '').toLowerCase();
    return [
      'auth_required',
      'mfa_required',
      'captcha_required',
      'manual',
      'manual_takeover',
      'site_changed',
      'unknown_question',
      'action_required',
      'ambiguous_submission',
    ].includes(js);
  }

  isCancellable(app: ApplicationItem): boolean {
    if (!app.job_id) return false;
    const js = (app.job_state || app.automation_state || '').toLowerCase();
    return ['ready', 'claimed', 'navigating', 'filling', 'validating', 'retry_wait'].includes(js);
  }

  statusLabel(app: ApplicationItem): string {
    const raw = app.job_state || app.status || 'pending';
    return raw.replace(/_/g, ' ');
  }

  statusPillClass(app: ApplicationItem): string {
    const s = (app.job_state || app.status || 'pending').toLowerCase();
    if (s === 'applied' || s === 'submitted') {
      return 'bg-emerald-950/70 text-emerald-300 border-emerald-800/80';
    }
    if (this.isActionRequired(app)) {
      return 'bg-amber-950/70 text-amber-300 border-amber-800/80';
    }
    if (s.includes('fail') || s === 'error') {
      return 'bg-rose-950/70 text-rose-300 border-rose-800/80';
    }
    if (['ready', 'claimed', 'navigating', 'filling', 'validating'].includes(s)) {
      return 'bg-sky-950/70 text-sky-300 border-sky-800/80';
    }
    return 'bg-slate-800/80 text-slate-300 border-slate-700/80';
  }

  openLiveView(jobId?: string): void {
    if (jobId) this.state.vnc.activeTakeoverJobId.set(jobId);
    void this.router.navigate(['/live-view']);
  }

  goToScraping(): void {
    void this.router.navigate(['/scraping']);
  }
}
