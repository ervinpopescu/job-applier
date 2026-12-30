import { CommonModule } from '@angular/common';
import { Component, type OnInit, computed, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { IconComponent } from '../../components/icon.component';
import type { TrackerRecord } from '../../models/types';
import { DashboardStateService } from '../../services/dashboard-state.service';

export type TimeRangeKey = 'all' | '24h' | '7d' | '30d';

@Component({
  selector: 'app-metrics-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-6">
      <!-- Header + Time Range / Export -->
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">Pipeline Metrics</h1>
          <p class="text-xs text-slate-400 mt-1">
            Monitor conversion funnel, platform distribution, and tracked application outcomes.
          </p>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <div
            class="inline-flex rounded-xl bg-slate-900 border border-slate-800 p-0.5 text-xs"
            role="group"
            aria-label="Time range"
          >
            <button
              *ngFor="let range of timeRanges"
              type="button"
              (click)="setTimeRange(range.key)"
              [attr.aria-pressed]="timeRange() === range.key"
              class="px-2.5 py-1 rounded-lg font-medium transition"
              [ngClass]="
                timeRange() === range.key
                  ? 'bg-slate-100 text-slate-950'
                  : 'text-slate-400 hover:text-slate-200'
              "
            >
              {{ range.label }}
            </button>
          </div>

          <a
            [href]="state.api.getTrackerExportCsvUrl()"
            download="applications_tracker.csv"
            class="px-3 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="download" className="w-3.5 h-3.5"></app-icon>
            <span>Export CSV</span>
          </a>
        </div>
      </div>

      <!-- Top KPI Strip (Server-side totals for All time; clearly labeled loaded-window stats for 24h/7d/30d) -->
      <div
        *ngIf="timeRange() !== 'all' && state.hasMoreTracker()"
        class="rounded-xl bg-amber-950/25 border border-amber-700/40 px-3.5 py-2 text-[11px] text-amber-200"
      >
        Time-range counts reflect the {{ state.trackerRecords().length }} loaded rows (of
        {{ state.trackerTotal() }} total). Load more rows below to include older records.
      </div>
      <div class="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4">
          <div class="flex items-center justify-between text-[11px] text-slate-400">
            <span>Total Tracked</span>
            <span class="font-mono text-slate-400">{{ rangeLabel() }}</span>
          </div>
          <div class="mt-2 text-2xl font-semibold text-slate-50 tabular-nums">
            {{ rangeStats().total | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{ state.automationFunnel()?.generated_artifacts ?? 0 | number }} artifacts generated
          </div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4">
          <div class="flex items-center justify-between text-[11px] text-slate-400">
            <span>Applied / Completed</span>
            <span
              class="font-mono text-[11px] tabular-nums"
              [ngClass]="rangeStats().applyRate > 0 ? 'text-emerald-400' : 'text-slate-400'"
            >
              {{ rangeStats().applyRate }}%
            </span>
          </div>
          <div class="mt-2 text-2xl font-semibold text-slate-50 tabular-nums">
            {{ rangeStats().applied | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{ state.automationFunnel()?.manual_applied ?? 0 | number }} manual,
            {{ state.automationFunnel()?.verified_autonomous_submissions ?? 0 | number }} verified
            auto
          </div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4">
          <div class="flex items-center justify-between text-[11px] text-slate-400">
            <span>Auth / Site Blocked</span>
            <span
              class="font-mono text-[11px] tabular-nums"
              [ngClass]="blockedCount() > 0 ? 'text-amber-400' : 'text-slate-400'"
            >
              {{ blockedCount() > 0 ? 'Needs attention' : 'Clear' }}
            </span>
          </div>
          <div
            class="mt-2 text-2xl font-semibold tabular-nums"
            [ngClass]="blockedCount() > 0 ? 'text-amber-400' : 'text-slate-50'"
          >
            {{ blockedCount() | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{ state.automationFunnel()?.current_auth_blocked_jobs ?? 0 }} auth,
            {{ state.automationFunnel()?.current_site_changed_jobs ?? 0 }} site changed
          </div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4">
          <div class="flex items-center justify-between text-[11px] text-slate-400">
            <span>Failed / Retrying</span>
            <span
              class="font-mono text-[11px] tabular-nums"
              [ngClass]="rangeStats().failed > 0 ? 'text-rose-400' : 'text-slate-400'"
            >
              {{ rangeStats().failRate }}%
            </span>
          </div>
          <div
            class="mt-2 text-2xl font-semibold tabular-nums"
            [ngClass]="rangeStats().failed > 0 ? 'text-rose-400' : 'text-slate-50'"
          >
            {{ rangeStats().failed | number }}
          </div>
          <div class="mt-1 text-[11px] text-slate-400">
            {{
              (state.automationFunnel()?.current_retry_wait_jobs ?? 0) +
                (state.automationFunnel()?.job_states?.['failed_retryable'] ?? 0)
            }}
            retryable,
            {{ state.automationFunnel()?.current_permanent_failures ?? 0 }} permanent jobs
          </div>
        </div>
      </div>

      <!-- Detailed Funnel Summary Row -->
      <div
        *ngIf="state.automationFunnel() as f"
        class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-6 gap-2.5 text-xs"
      >
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Runnable</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.runnable_jobs | number }}
          </div>
        </div>
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Total Attempts</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.total_attempts | number }}
          </div>
        </div>
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Applied Artifacts</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.applied_artifacts | number }}
          </div>
        </div>
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Unqueued</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.unqueued_artifacts | number }}
          </div>
        </div>
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Permanent Fails</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.current_permanent_failures | number }}
          </div>
        </div>
        <div class="rounded-xl bg-slate-900/70 border border-slate-800 px-3 py-2.5">
          <div class="text-[11px] text-slate-400">Skipped</div>
          <div class="text-base font-semibold text-slate-100 tabular-nums">
            {{ f.current_skipped_jobs | number }}
          </div>
        </div>
      </div>

      <!-- Charts Row: Funnel Breakdown + Platform Distribution -->
      <div class="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
          <div class="flex items-center justify-between">
            <div>
              <h2 class="text-sm font-semibold text-slate-100">Automation Funnel</h2>
              <p class="text-[11px] text-slate-400">
                Progress from tailored package to confirmed application
              </p>
            </div>
            <span *ngIf="state.funnelError()" class="text-[11px] text-amber-400">Degraded</span>
          </div>

          <div *ngIf="funnelStages().length === 0" class="py-8 text-center text-xs text-slate-400">
            No funnel metrics available yet.
          </div>

          <div *ngIf="funnelStages().length > 0" class="space-y-3">
            <div *ngFor="let stage of funnelStages()" class="space-y-1">
              <div class="flex items-center justify-between text-xs">
                <span class="text-slate-300">{{ stage.label }}</span>
                <span class="font-mono text-slate-200 tabular-nums">
                  {{ stage.value | number }}
                  <span class="text-slate-400 text-[11px]">({{ stage.pct }}%)</span>
                </span>
              </div>
              <div class="h-2 rounded-full bg-slate-950 overflow-hidden border border-slate-800/80">
                <div
                  class="h-full rounded-full transition-all duration-300"
                  [ngClass]="stage.barClass"
                  [style.width.%]="stage.pct"
                ></div>
              </div>
            </div>
          </div>
        </div>

        <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
          <div>
            <h2 class="text-sm font-semibold text-slate-100">Platform Breakdown</h2>
            <p class="text-[11px] text-slate-400">
              Tracked applications grouped by job board or ATS
            </p>
          </div>

          <div
            *ngIf="platformBreakdown().length === 0"
            class="py-8 text-center text-xs text-slate-400 border border-dashed border-slate-800 rounded-xl"
          >
            No tracked records in the selected time range.
          </div>

          <div *ngIf="platformBreakdown().length > 0" class="space-y-3">
            <div *ngFor="let p of platformBreakdown()" class="space-y-1">
              <div class="flex items-center justify-between text-xs">
                <span class="capitalize text-slate-200 font-medium">{{ p.name }}</span>
                <span class="font-mono text-slate-300 tabular-nums">
                  {{ p.count | number }} ({{ p.pct }}%)
                </span>
              </div>
              <div class="h-2 rounded-full bg-slate-950 overflow-hidden border border-slate-800/80">
                <div
                  class="h-full rounded-full bg-slate-400/70 transition-all duration-300"
                  [style.width.%]="p.pct"
                ></div>
              </div>
            </div>
          </div>
        </div>
      </div>

      <!-- Application Tracker Table -->
      <div class="rounded-2xl bg-slate-900/90 border border-slate-800 overflow-hidden">
        <div
          class="p-4 border-b border-slate-800 flex flex-wrap items-center justify-between gap-3"
        >
          <div>
            <h2 class="text-sm font-semibold text-slate-100">Application History &amp; Tracker</h2>
            <p class="text-[11px] text-slate-400">
              Update outcomes, inspect diagnostics, or requeue applications.
            </p>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <button
              *ngIf="selectedVisibleRecords().length > 0"
              type="button"
              [disabled]="state.isTrackerFilterTransitioning()"
              (click)="state.sendSelectedTrackerToQueue(selectedVisibleRecords())"
              class="px-3 py-1.5 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold transition disabled:opacity-50 disabled:cursor-not-allowed"
            >
              Queue Selected ({{ selectedVisibleRecords().length }})
            </button>
            <button
              *ngIf="visibleRecords().length > 0"
              type="button"
              [disabled]="state.isTrackerFilterTransitioning()"
              (click)="state.sendAllTrackerToQueue(visibleRecords(), rangeLabel())"
              class="px-3 py-1.5 rounded-xl bg-slate-800 hover:bg-slate-700 border border-slate-700 text-slate-200 text-xs font-medium transition disabled:opacity-50 disabled:cursor-not-allowed"
            >
              Queue All ({{ queueAllCount() }})
            </button>
            <select
              [ngModel]="state.trackerFilter()"
              (ngModelChange)="state.setTrackerFilter($event)"
              aria-label="Filter tracker by status"
              class="rounded-xl bg-slate-950 border border-slate-800 px-3 py-1.5 text-xs text-slate-300 focus:outline-none"
            >
              <option value="">All Statuses</option>
              <option value="pending">Pending</option>
              <option value="ready">Ready</option>
              <option value="manual">Manual</option>
              <option value="unknown_question">Unknown Question</option>
              <option value="applied">Applied</option>
              <option value="auto_filled">Auto-filled</option>
              <option value="filled_only">Filled Only</option>
              <option value="interviewing">Interviewing</option>
              <option value="skipped">Skipped</option>
              <option value="failed">Failed</option>
              <option value="failed_retryable">Failed (Retryable)</option>
              <option value="failed_permanent">Failed (Permanent)</option>
            </select>
          </div>
        </div>

        <div class="overflow-x-auto">
          <table class="w-full text-left border-collapse text-xs">
            <thead>
              <tr
                class="border-b border-slate-800 bg-slate-950/60 text-slate-400 uppercase tracking-wider text-[10px]"
              >
                <th class="py-3 px-4 w-10 text-center">
                  <input
                    type="checkbox"
                    [checked]="isAllSelected()"
                    [disabled]="state.isTrackerFilterTransitioning()"
                    (change)="toggleSelectAll()"
                    aria-label="Select all visible tracker rows"
                    class="rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0 disabled:opacity-50 disabled:cursor-not-allowed"
                  />
                </th>
                <th [attr.aria-sort]="ariaSort('timestamp')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('timestamp')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Date
                  </button>
                </th>
                <th [attr.aria-sort]="ariaSort('company')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('company')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Company
                  </button>
                </th>
                <th [attr.aria-sort]="ariaSort('title')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('title')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Role
                  </button>
                </th>
                <th [attr.aria-sort]="ariaSort('platform')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('platform')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Platform
                  </button>
                </th>
                <th [attr.aria-sort]="ariaSort('status')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('status')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Status
                  </button>
                </th>
                <th [attr.aria-sort]="ariaSort('submission_type')" class="py-3 px-4">
                  <button
                    type="button"
                    (click)="toggleSort('submission_type')"
                    class="hover:text-white uppercase tracking-wider"
                  >
                    Submission
                  </button>
                </th>
                <th class="py-3 px-4 text-right">Actions</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-slate-800/60">
              <tr
                *ngFor="let rec of visibleRecords(); trackBy: trackByRecord"
                class="hover:bg-slate-800/35 transition"
              >
                <td class="py-3 px-4 text-center">
                  <input
                    type="checkbox"
                    [checked]="isSelected(rec)"
                    [disabled]="state.isTrackerFilterTransitioning()"
                    (change)="toggleRowSelection(rec)"
                    [attr.aria-label]="'Select ' + (rec.company || 'record')"
                    class="rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0 disabled:opacity-50 disabled:cursor-not-allowed"
                  />
                </td>
                <td
                  class="py-3 px-4 font-mono text-[11px] text-slate-400 whitespace-nowrap"
                  [title]="rec.timestamp || ''"
                >
                  {{ formatTimestamp(rec.timestamp) }}
                </td>
                <td class="py-3 px-4 font-semibold text-slate-100">
                  {{ rec.company || '-' }}
                </td>
                <td class="py-3 px-4 text-slate-300 max-w-xs truncate">
                  {{ rec.title || '-' }}
                </td>
                <td class="py-3 px-4">
                  <span
                    class="px-2 py-0.5 rounded-full text-[10px] font-semibold"
                    [ngClass]="state.getPlatformBadgeClass(rec.platform)"
                  >
                    {{ rec.platform || 'Generic' }}
                  </span>
                </td>
                <td class="py-3 px-4">
                  <select
                    #statusSelect
                    [ngModel]="rec.status"
                    (ngModelChange)="onStatusChange(rec, $event, statusSelect)"
                    [disabled]="isFolderOnly(rec)"
                    [title]="
                      isFolderOnly(rec)
                        ? 'Status edits are unavailable for folder-only records'
                        : 'Update application status'
                    "
                    aria-label="Update application status"
                    class="rounded-lg bg-slate-950 border border-slate-800 px-2 py-1 text-[11px] text-slate-200 focus:outline-none disabled:opacity-50 disabled:cursor-not-allowed"
                  >
                    <option value="pending">Pending</option>
                    <option value="ready">Ready</option>
                    <option value="manual">Manual</option>
                    <option value="unknown_question">Unknown Question</option>
                    <option value="applied">Applied</option>
                    <option value="auto_filled">Auto-filled</option>
                    <option value="filled_only">Filled Only</option>
                    <option value="interviewing">Interviewing</option>
                    <option value="offered">Offered</option>
                    <option value="rejected">Rejected</option>
                    <option value="skipped">Skipped</option>
                    <option value="failed">Failed</option>
                    <option value="failed_retryable">Failed (Retryable)</option>
                    <option value="failed_permanent">Failed (Permanent)</option>
                    <option *ngIf="!isKnownStatus(rec.status)" [value]="rec.status">
                      {{ formatStatusLabel(rec.status) }}
                    </option>
                  </select>
                </td>
                <td class="py-3 px-4 text-[11px] text-slate-400">
                  {{ rec.submission_type || 'manual' }}
                </td>
                <td class="py-3 px-4 text-right space-x-1.5 whitespace-nowrap">
                  <button
                    *ngIf="rec.folder_name"
                    type="button"
                    (click)="openDiagnostics(rec)"
                    class="px-2 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-300 text-[11px] transition"
                  >
                    Diagnostics
                  </button>
                  <button
                    type="button"
                    [disabled]="state.isLoadingTracker() || state.isTrackerStatusUpdating(rec)"
                    (click)="state.requeueApp(rec)"
                    class="px-2 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-[11px] transition disabled:opacity-50"
                  >
                    Requeue
                  </button>
                </td>
              </tr>

              <tr
                *ngIf="state.resourceStates().tracker.error && state.trackerRecords().length === 0"
              >
                <td colspan="8" class="py-10 text-center text-rose-300">
                  <div class="space-y-2">
                    <div class="font-semibold text-rose-200">
                      Unable to load application tracker
                    </div>
                    <div class="text-xs text-rose-300/90">
                      {{
                        state.resourceStates().tracker.error?.message || 'Server request failed.'
                      }}
                    </div>
                    <button
                      type="button"
                      (click)="state.retryFailedResources()"
                      class="mt-1 px-3 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 text-white text-xs font-semibold transition"
                    >
                      Retry tracker
                    </button>
                  </div>
                </td>
              </tr>

              <tr *ngIf="!state.resourceStates().tracker.error && visibleRecords().length === 0">
                <td colspan="8" class="py-10 text-center text-slate-400">
                  No applications match the active status and time-range filters.
                </td>
              </tr>
            </tbody>
          </table>
        </div>

        <div
          *ngIf="state.hasMoreTracker()"
          class="p-4 border-t border-slate-800 flex items-center justify-between text-xs text-slate-400"
        >
          <span class="tabular-nums">
            Showing {{ state.trackerRecords().length | number }} of
            {{ state.trackerTotal() | number }}
          </span>
          <button
            type="button"
            (click)="state.loadMoreTracker()"
            [disabled]="!state.canLoadMoreTracker()"
            class="px-4 py-1.5 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-semibold disabled:opacity-50 transition"
          >
            {{ state.isLoadingMoreTracker() ? 'Loading...' : 'Load More' }}
          </button>
        </div>
      </div>
    </div>
  `,
})
export class MetricsComponent implements OnInit {
  readonly state = inject(DashboardStateService);

  timeRange = signal<TimeRangeKey>('all');

  readonly timeRanges: { key: TimeRangeKey; label: string }[] = [
    { key: 'all', label: 'All' },
    { key: '30d', label: '30d' },
    { key: '7d', label: '7d' },
    { key: '24h', label: '24h' },
  ];

  ngOnInit(): void {
    this.state.loadTracker();
    this.state.fetchAutomationFunnel().subscribe();
  }

  rangeLabel = computed(() => {
    switch (this.timeRange()) {
      case '24h':
        return '24h';
      case '7d':
        return '7d';
      case '30d':
        return '30d';
      default:
        return 'All time';
    }
  });

  visibleRecords = computed(() => {
    const records = this.state.filteredTrackerRecords();
    const range = this.timeRange();
    if (range === 'all') return records;
    const hours = range === '24h' ? 24 : range === '7d' ? 24 * 7 : 24 * 30;
    const cutoff = Date.now() - hours * 3600 * 1000;
    return records.filter((rec) => {
      const ts = Date.parse(rec.timestamp || '');
      return Number.isFinite(ts) && ts >= cutoff;
    });
  });

  selectedVisibleRecords = computed(() => {
    if (this.state.isTrackerFilterTransitioning()) return [];
    const selected = this.state.selectedTrackerKeys();
    return this.visibleRecords().filter((r) => selected.has(this.state.trackerRowKey(r)));
  });

  setTimeRange(range: TimeRangeKey): void {
    if (this.timeRange() === range) return;
    this.timeRange.set(range);
    const visibleKeys = new Set(this.visibleRecords().map((r) => this.state.trackerRowKey(r)));
    this.state.selectedTrackerKeys.update((prev) => {
      const next = new Set<string>();
      for (const key of prev) {
        if (visibleKeys.has(key)) next.add(key);
      }
      return next;
    });
  }

  isFolderOnly(rec: TrackerRecord): boolean {
    return this.state.isFolderOnly(rec) || !rec.id?.trim();
  }

  onStatusChange(rec: TrackerRecord, nextStatus: string, selectEl?: HTMLSelectElement): void {
    if (this.isFolderOnly(rec) || nextStatus === rec.status) {
      if (selectEl) selectEl.value = rec.status;
      return;
    }
    const previousStatus = rec.status;
    this.state.updateTrackerStatus(rec.job_url, nextStatus, {
      appId: rec.id,
      onError: (restoredStatus?: string) => {
        if (selectEl) selectEl.value = restoredStatus ?? previousStatus;
      },
    });
  }

  openDiagnostics(rec: TrackerRecord): void {
    if (rec.id && !this.isFolderOnly(rec)) {
      this.state.openDiagnostics(rec.id);
    } else if (rec.folder_name) {
      this.state.openDiagnostics(rec.folder_name, 'applied');
    }
  }

  queueAllCount = computed(() => {
    const useExact = this.timeRange() !== 'all' || !this.state.hasMoreTracker();
    return useExact ? this.visibleRecords().length : this.state.trackerTotal();
  });

  rangeStats = computed(() => {
    // For "All time", derive totals from the deduplicated tracker population (SQLite + folder-only).
    if (this.timeRange() === 'all') {
      const summary = this.state.trackerSummary();
      const { total, applied, failed } = summary;
      return {
        total,
        applied,
        failed,
        applyRate: total > 0 ? Math.round((applied / total) * 100) : 0,
        failRate: total > 0 ? Math.round((failed / total) * 100) : 0,
      };
    }

    const records = this.visibleRecords();
    const total = records.length;
    const applied = records.filter((r) =>
      ['applied', 'interviewing', 'offered'].includes((r.status || '').toLowerCase()),
    ).length;
    const failed = records.filter((r) => r.failed).length;
    return {
      total,
      applied,
      failed,
      applyRate: total > 0 ? Math.round((applied / total) * 100) : 0,
      failRate: total > 0 ? Math.round((failed / total) * 100) : 0,
    };
  });

  ariaSort(
    col: 'timestamp' | 'company' | 'title' | 'platform' | 'status' | 'submission_type',
  ): 'ascending' | 'descending' | 'none' {
    if (this.state.trackerSortCol() !== col) return 'none';
    return this.state.trackerSortAsc() ? 'ascending' : 'descending';
  }

  blockedCount = computed(() => {
    const f = this.state.automationFunnel();
    if (!f) return 0;
    return (f.current_auth_blocked_jobs || 0) + (f.current_site_changed_jobs || 0);
  });

  funnelStages = computed(() => {
    const f = this.state.automationFunnel();
    if (!f) return [];
    const base = Math.max(f.generated_artifacts || 0, f.jobs_tracked || 0, 1);
    const pct = (n: number) => Math.min(100, Math.round((Math.max(0, n) / base) * 100));
    return [
      {
        label: 'Generated Artifacts',
        value: f.generated_artifacts || 0,
        pct: pct(f.generated_artifacts || 0),
        barClass: 'bg-slate-400',
      },
      {
        label: 'Queued / Tracked Jobs',
        value: f.jobs_tracked || 0,
        pct: pct(f.jobs_tracked || 0),
        barClass: 'bg-sky-400',
      },
      {
        label: 'Attempted by Worker',
        value: f.jobs_with_attempt || 0,
        pct: pct(f.jobs_with_attempt || 0),
        barClass: 'bg-slate-300',
      },
      {
        label: 'Applied (Manual + Verified)',
        value: (f.manual_applied || 0) + (f.verified_autonomous_submissions || 0),
        pct: pct((f.manual_applied || 0) + (f.verified_autonomous_submissions || 0)),
        barClass: 'bg-emerald-500',
      },
    ];
  });

  platformBreakdown = computed(() => {
    if (this.timeRange() === 'all') {
      const serverPlatforms = this.state.trackerSummary().platforms;
      if (Object.keys(serverPlatforms).length > 0) {
        const entries = Object.entries(serverPlatforms);
        const total = entries.reduce((sum, [, count]) => sum + count, 0) || 1;
        return entries
          .sort((a, b) => b[1] - a[1])
          .slice(0, 8)
          .map(([name, count]) => ({
            name,
            count,
            pct: Math.round((count / total) * 100),
          }));
      }
    }
    const records = this.visibleRecords();
    const counts = new Map<string, number>();
    for (const r of records) {
      const key = (r.platform || 'generic').toLowerCase();
      counts.set(key, (counts.get(key) || 0) + 1);
    }
    const total = records.length || 1;
    return Array.from(counts.entries())
      .sort((a, b) => b[1] - a[1])
      .slice(0, 8)
      .map(([name, count]) => ({
        name,
        count,
        pct: Math.round((count / total) * 100),
      }));
  });

  toggleSort(
    col: 'timestamp' | 'company' | 'title' | 'platform' | 'status' | 'submission_type',
  ): void {
    if (this.state.trackerSortCol() === col) {
      this.state.trackerSortAsc.update((a) => !a);
    } else {
      this.state.trackerSortCol.set(col);
      this.state.trackerSortAsc.set(false);
    }
  }

  isSelected(row: TrackerRecord): boolean {
    return this.state.selectedTrackerKeys().has(this.state.trackerRowKey(row));
  }

  toggleRowSelection(row: TrackerRecord): void {
    if (this.state.isTrackerFilterTransitioning()) return;
    this.state.selectedTrackerKeys.update((prev) => {
      const next = new Set(prev);
      const key = this.state.trackerRowKey(row);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }

  isAllSelected(): boolean {
    if (this.state.isTrackerFilterTransitioning()) return false;
    const rows = this.visibleRecords();
    return rows.length > 0 && rows.every((r) => this.isSelected(r));
  }

  toggleSelectAll(): void {
    if (this.state.isTrackerFilterTransitioning()) return;
    const rows = this.visibleRecords();
    if (this.isAllSelected()) {
      this.state.selectedTrackerKeys.set(new Set());
    } else {
      this.state.selectedTrackerKeys.set(new Set(rows.map((r) => this.state.trackerRowKey(r))));
    }
  }

  private static readonly KNOWN_STATUSES = new Set([
    'pending',
    'ready',
    'manual',
    'unknown_question',
    'applied',
    'auto_filled',
    'filled_only',
    'interviewing',
    'offered',
    'rejected',
    'skipped',
    'failed',
    'failed_retryable',
    'failed_permanent',
  ]);

  private static readonly TIMESTAMP_FORMATTER = new Intl.DateTimeFormat('en-US', {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  });

  isKnownStatus(status: string | undefined): boolean {
    return MetricsComponent.KNOWN_STATUSES.has(status || '');
  }

  formatStatusLabel(status: string | undefined): string {
    const raw = (status || '').trim();
    if (!raw) return 'Unknown';
    return raw.replace(/_/g, ' ').replace(/\b\w/g, (ch) => ch.toUpperCase());
  }

  formatTimestamp(raw: string | undefined): string {
    const text = (raw || '').trim();
    if (!text) return '-';
    const normalized = /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}/.test(text) ? text.replace(' ', 'T') : text;
    const parsed = new Date(normalized);
    if (Number.isNaN(parsed.getTime())) return text;
    return MetricsComponent.TIMESTAMP_FORMATTER.format(parsed);
  }

  readonly trackByRecord = (_index: number, rec: TrackerRecord): string =>
    this.state.trackerRowKey(rec);
}
