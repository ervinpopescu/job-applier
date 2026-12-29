import { CommonModule } from '@angular/common';
import {
  Component,
  type ElementRef,
  ViewChild,
  computed,
  effect,
  inject,
  signal,
} from '@angular/core';
import { FormsModule } from '@angular/forms';
import { IconComponent } from '../../components/icon.component';
import type { LogEntry } from '../../models/types';
import { DashboardStateService } from '../../services/dashboard-state.service';

const DEFAULT_WINDOW = 250;

export interface HighlightSegment {
  text: string;
  match: boolean;
}

@Component({
  selector: 'app-console-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-4">
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-3">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">Execution Console</h1>
          <p class="text-xs text-slate-400 mt-1">
            Inspect live pipeline, scraper, auth, and automation events with stream pause and
            keyword search.
          </p>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            (click)="togglePauseStream()"
            class="px-3 py-1.5 rounded-xl border text-xs font-semibold inline-flex items-center gap-1.5 transition"
            [ngClass]="
              streamPaused()
                ? 'bg-amber-950/50 border-amber-600/60 text-amber-200 hover:bg-amber-950/80'
                : 'bg-slate-900 border-slate-800 text-slate-200 hover:bg-slate-800'
            "
          >
            <app-icon [name]="streamPaused() ? 'play' : 'pause'" className="w-3.5 h-3.5"></app-icon>
            <span>
              {{
                streamPaused()
                  ? 'Resume Stream' + (pausedDelta() > 0 ? ' (+' + pausedDelta() + ')' : '')
                  : 'Pause Stream'
              }}
            </span>
          </button>

          <button
            type="button"
            (click)="state.clearConsoleLogs()"
            class="px-3 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="trash-2" className="w-3.5 h-3.5"></app-icon>
            <span>Clear</span>
          </button>
        </div>
      </div>

      <!-- Filter & Search Bar -->
      <div
        class="rounded-2xl bg-slate-900/90 border border-slate-800 p-3 flex flex-col lg:flex-row lg:items-center justify-between gap-3"
      >
        <div class="flex flex-wrap items-center gap-1.5" role="group" aria-label="Log level filter">
          <button
            *ngFor="let lvl of levels"
            type="button"
            (click)="levelFilter.set(lvl.key)"
            [attr.aria-pressed]="levelFilter() === lvl.key"
            class="px-2.5 py-1 rounded-lg text-xs font-medium border transition inline-flex items-center gap-1.5"
            [ngClass]="
              levelFilter() === lvl.key
                ? 'bg-slate-100 text-slate-950 border-slate-100'
                : 'bg-slate-950 text-slate-300 border-slate-800 hover:border-slate-700'
            "
          >
            <span>{{ lvl.label }}</span>
            <span
              class="text-[10px] tabular-nums px-1 rounded"
              [ngClass]="
                levelFilter() === lvl.key ? 'bg-slate-950/15 text-slate-900' : lvl.badgeClass
              "
            >
              {{ countByLevel(lvl.key) }}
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
              [ngModel]="searchKeyword()"
              (ngModelChange)="searchKeyword.set($event)"
              placeholder="Filter logs by keyword..."
              aria-label="Filter console logs"
              class="w-full sm:w-56 pl-8 pr-3 py-1.5 rounded-xl bg-slate-950 border border-slate-800 text-xs text-slate-100 placeholder:text-slate-400 focus:outline-none focus:border-slate-600"
            />
          </div>

          <select
            [ngModel]="categoryFilter()"
            (ngModelChange)="categoryFilter.set($event)"
            aria-label="Filter by category"
            class="rounded-xl bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-300 focus:outline-none"
          >
            <option value="">All Categories</option>
            <option *ngFor="let cat of availableCategories()" [value]="cat">{{ cat }}</option>
          </select>
        </div>
      </div>

      <!-- Log Stream Viewport -->
      <div
        class="relative rounded-2xl bg-slate-950 border border-slate-800 overflow-hidden flex flex-col h-[64dvh] min-h-[380px]"
      >
        <!-- Top Bounded Banner -->
        <div
          *ngIf="hiddenOlderCount() > 0"
          class="px-4 py-2 bg-slate-900/90 border-b border-slate-800 flex items-center justify-between text-[11px] text-slate-400"
        >
          <span>
            Showing latest {{ visibleLogs().length }} of {{ filteredLogs().length }} matching
            entries (bounded for responsiveness)
          </span>
          <button
            type="button"
            (click)="loadOlderLogs()"
            class="text-emerald-400 hover:underline font-medium"
          >
            Show 250 older
          </button>
        </div>

        <div
          #scrollViewport
          (scroll)="onViewportScroll()"
          class="flex-1 overflow-y-auto p-3 font-mono text-xs divide-y divide-slate-900/90"
        >
          <div
            *ngIf="visibleLogs().length === 0"
            class="h-full flex flex-col items-center justify-center text-center p-8 text-slate-400"
          >
            <app-icon name="terminal" className="w-8 h-8 text-slate-700 mb-2"></app-icon>
            <p class="text-xs font-medium text-slate-400">No console events match your filters</p>
            <p class="text-[11px] text-slate-400 mt-1">
              {{
                rawLogs().length === 0
                  ? 'Logs appear here automatically as scraping, API, or automation jobs run.'
                  : 'Clear the search keyword or switch level filters to see all ' +
                    rawLogs().length +
                    ' events.'
              }}
            </p>
          </div>

          <div
            *ngFor="let row of visibleLogs(); let i = index; trackBy: trackByLogRow"
            class="py-1.5 px-2 rounded-lg hover:bg-slate-900/70 transition-colors"
          >
            <button
              type="button"
              (click)="toggleRow(row.key)"
              class="w-full text-left flex items-start gap-2.5"
              [attr.aria-expanded]="expandedKey() === row.key"
            >
              <app-icon
                [name]="expandedKey() === row.key ? 'chevron-down' : 'chevron-right'"
                className="w-3.5 h-3.5 text-slate-600 mt-0.5 shrink-0"
              ></app-icon>
              <span class="text-[10px] text-slate-400 tabular-nums shrink-0 pt-0.5">
                {{ row.entry.time }}
              </span>
              <span
                class="px-1.5 py-0.5 rounded text-[9px] font-bold uppercase tracking-wider shrink-0 border"
                [ngClass]="levelBadgeClass(row.entry.level)"
              >
                {{ row.entry.level }}
              </span>
              <span class="text-[11px] text-slate-400 shrink-0">
                [{{ row.entry.category || 'System' }}]
              </span>
              <span
                class="text-[11px] text-slate-200 flex-1 min-w-0 break-all sm:break-words leading-relaxed"
              >
                <ng-container *ngFor="let seg of highlightMessage(row.entry.message)">
                  <mark *ngIf="seg.match" class="bg-amber-400/30 text-amber-200 rounded px-0.5">{{
                    seg.text
                  }}</mark>
                  <ng-container *ngIf="!seg.match">{{ seg.text }}</ng-container>
                </ng-container>
              </span>
            </button>

            <!-- Expandable Details -->
            <div
              *ngIf="expandedKey() === row.key"
              class="mt-2 ml-6 p-3 rounded-xl bg-slate-900/90 border border-slate-800 space-y-2 text-[11px]"
            >
              <div class="flex flex-wrap items-center justify-between gap-2 text-slate-400">
                <div class="flex flex-wrap gap-3">
                  <span
                    >Timestamp: <strong class="text-slate-200">{{ row.entry.time }}</strong></span
                  >
                  <span
                    >Level: <strong class="text-slate-200">{{ row.entry.level }}</strong></span
                  >
                  <span
                    >Category:
                    <strong class="text-slate-200">{{
                      row.entry.category || 'System'
                    }}</strong></span
                  >
                </div>
                <button
                  type="button"
                  (click)="copyLogEntry(row.entry)"
                  class="px-2 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-[10px] font-sans font-medium inline-flex items-center gap-1 transition"
                >
                  <app-icon name="copy" className="w-3 h-3"></app-icon>
                  <span>Copy</span>
                </button>
              </div>
              <pre
                class="text-slate-200 whitespace-pre-wrap break-words bg-slate-950 p-2.5 rounded-lg border border-slate-800/80"
                >{{ row.entry.message }}</pre>
            </div>
          </div>
        </div>

        <!-- Jump to Bottom Floating Pill -->
        <button
          *ngIf="!autoScroll() && visibleLogs().length > 0"
          type="button"
          (click)="jumpToBottom()"
          class="absolute bottom-4 right-5 px-3 py-1.5 rounded-full bg-slate-100 hover:bg-white text-slate-950 text-xs font-semibold shadow-lg inline-flex items-center gap-1.5 transition"
        >
          <app-icon name="arrow-down" className="w-3.5 h-3.5"></app-icon>
          <span>Jump to bottom</span>
        </button>

        <!-- Console Footer -->
        <div
          class="px-4 py-2 bg-slate-900/90 border-t border-slate-800 flex flex-wrap items-center justify-between gap-2 text-[11px] font-mono text-slate-400"
        >
          <span class="tabular-nums">
            {{ visibleLogs().length }} shown / {{ filteredLogs().length }} matched /
            {{ rawLogs().length }} total
          </span>
          <div class="flex items-center gap-3">
            <span>Auto-scroll: {{ autoScroll() ? 'ON' : 'PAUSED' }}</span>
            <span>Stream: {{ streamPaused() ? 'PAUSED' : 'LIVE' }}</span>
          </div>
        </div>
      </div>
    </div>
  `,
})
export class ConsoleComponent {
  readonly state = inject(DashboardStateService);

  @ViewChild('scrollViewport') scrollViewport?: ElementRef<HTMLDivElement>;

  levelFilter = signal<'' | 'ERROR' | 'WARN' | 'INFO' | 'SUCCESS'>('');
  categoryFilter = signal('');
  searchKeyword = signal('');
  streamPaused = signal(false);
  pausedSnapshot = signal<LogEntry[]>([]);
  autoScroll = signal(true);
  renderLimit = signal(DEFAULT_WINDOW);
  expandedKey = signal<string | null>(null);

  readonly levels: {
    key: '' | 'ERROR' | 'WARN' | 'INFO' | 'SUCCESS';
    label: string;
    badgeClass: string;
  }[] = [
    { key: '', label: 'All', badgeClass: 'bg-slate-800 text-slate-400' },
    { key: 'ERROR', label: 'Error', badgeClass: 'bg-rose-950 text-rose-300' },
    { key: 'WARN', label: 'Warn', badgeClass: 'bg-amber-950 text-amber-300' },
    { key: 'INFO', label: 'Info', badgeClass: 'bg-sky-950 text-sky-300' },
    { key: 'SUCCESS', label: 'Success', badgeClass: 'bg-emerald-950 text-emerald-300' },
  ];

  liveLogs = computed(() => this.state.pipelineStatus()?.logs ?? []);

  rawLogs = computed(() => (this.streamPaused() ? this.pausedSnapshot() : this.liveLogs()));

  pausedDelta = computed(() => {
    if (!this.streamPaused()) return 0;
    const snap = this.pausedSnapshot();
    const live = this.liveLogs();
    if (snap.length === 0) return live.length;
    const last = snap[snap.length - 1];
    const sig = (e: LogEntry) => `${e.time}|${e.level}|${e.category}|${e.message}`;
    const lastSig = sig(last);
    // Search from the end so eviction at the 300-line ring buffer cap still counts accurately.
    for (let i = live.length - 1; i >= 0; i -= 1) {
      if (sig(live[i]) === lastSig) {
        return Math.max(0, live.length - 1 - i);
      }
    }
    return live.length;
  });

  availableCategories = computed(() => {
    const set = new Set<string>(['Pipeline', 'Auto-Apply', 'Auth', 'Scraper', 'System', 'HTTP']);
    for (const log of this.rawLogs()) {
      if (log.category) set.add(log.category);
    }
    return Array.from(set).sort();
  });

  filteredLogs = computed(() => {
    const level = this.levelFilter();
    const cat = this.categoryFilter().toLowerCase();
    const kw = this.searchKeyword().trim().toLowerCase();

    const seen = new Map<string, number>();
    return this.rawLogs()
      .map((entry) => {
        const base = `${entry.time}:${entry.level}:${entry.category}:${entry.message}`;
        const occ = seen.get(base) ?? 0;
        seen.set(base, occ + 1);
        return { entry, key: `${base}#${occ}` };
      })
      .filter(({ entry }) => {
        if (level && entry.level.toUpperCase() !== level) return false;
        if (cat && (entry.category || 'System').toLowerCase() !== cat) return false;
        if (
          kw &&
          !entry.message.toLowerCase().includes(kw) &&
          !(entry.category || '').toLowerCase().includes(kw)
        ) {
          return false;
        }
        return true;
      });
  });

  visibleLogs = computed(() => {
    const all = this.filteredLogs();
    const limit = this.renderLimit();
    return all.length > limit ? all.slice(all.length - limit) : all;
  });

  hiddenOlderCount = computed(() =>
    Math.max(0, this.filteredLogs().length - this.visibleLogs().length),
  );

  constructor() {
    effect(() => {
      // Trigger auto-scroll whenever visibleLogs grows and autoScroll is active.
      const count = this.visibleLogs().length;
      if (count > 0 && this.autoScroll() && !this.streamPaused()) {
        queueMicrotask(() => this.scrollToBottom());
      }
    });
  }

  countByLevel(level: string): number {
    const logs = this.rawLogs();
    if (!level) return logs.length;
    return logs.filter((l) => l.level.toUpperCase() === level).length;
  }

  togglePauseStream(): void {
    if (this.streamPaused()) {
      this.streamPaused.set(false);
      this.pausedSnapshot.set([]);
      if (this.autoScroll()) queueMicrotask(() => this.scrollToBottom());
    } else {
      this.pausedSnapshot.set([...this.liveLogs()]);
      this.streamPaused.set(true);
    }
  }

  onViewportScroll(): void {
    const el = this.scrollViewport?.nativeElement;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    // Smart auto-scroll: pause automatically when user scrolls up more than 32px.
    this.autoScroll.set(distanceFromBottom <= 32);
  }

  jumpToBottom(): void {
    this.autoScroll.set(true);
    this.scrollToBottom();
  }

  private scrollToBottom(): void {
    const el = this.scrollViewport?.nativeElement;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }

  loadOlderLogs(): void {
    this.renderLimit.update((v) => v + DEFAULT_WINDOW);
  }

  toggleRow(key: string): void {
    this.expandedKey.update((cur) => (cur === key ? null : key));
  }

  trackByLogRow(_index: number, item: { key: string }): string {
    return item.key;
  }

  levelBadgeClass(level: string): string {
    switch (level.toUpperCase()) {
      case 'ERROR':
        return 'bg-rose-950/80 text-rose-300 border-rose-800/80';
      case 'WARN':
        return 'bg-amber-950/80 text-amber-300 border-amber-800/80';
      case 'SUCCESS':
        return 'bg-emerald-950/80 text-emerald-300 border-emerald-800/80';
      default:
        return 'bg-slate-900 text-sky-300 border-slate-700/80';
    }
  }

  highlightMessage(message: string): HighlightSegment[] {
    const kw = this.searchKeyword().trim();
    if (!kw) return [{ text: message, match: false }];
    const lowerMsg = message.toLowerCase();
    const lowerKw = kw.toLowerCase();
    const segments: HighlightSegment[] = [];
    let cursor = 0;
    while (cursor < message.length) {
      const idx = lowerMsg.indexOf(lowerKw, cursor);
      if (idx === -1) {
        segments.push({ text: message.slice(cursor), match: false });
        break;
      }
      if (idx > cursor) {
        segments.push({ text: message.slice(cursor, idx), match: false });
      }
      segments.push({ text: message.slice(idx, idx + kw.length), match: true });
      cursor = idx + kw.length;
    }
    return segments;
  }

  copyLogEntry(entry: LogEntry): void {
    const text = `[${entry.time}] [${entry.level}] [${entry.category || 'System'}] ${entry.message}`;
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      void navigator.clipboard.writeText(text);
      this.state.showToast('Log line copied to clipboard.', 'info');
    }
  }
}
