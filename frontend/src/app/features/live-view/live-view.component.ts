import { CommonModule } from '@angular/common';
import {
  Component,
  type ElementRef,
  type OnDestroy,
  type OnInit,
  ViewChild,
  inject,
} from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Router } from '@angular/router';
import { IconComponent } from '../../components/icon.component';
import { DashboardStateService } from '../../services/dashboard-state.service';
import { TakeoverVncService } from '../../services/takeover-vnc.service';

@Component({
  selector: 'app-live-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-4">
      <!-- Header & Connection Controls -->
      <div class="flex flex-col md:flex-row md:items-center justify-between gap-3">
        <div>
          <h1 class="text-xl font-semibold tracking-tight text-slate-50">Live Browser View</h1>
          <p class="text-xs text-slate-400 mt-1">
            Inspect the protected automation display, claim interactive takeover, or resolve sign-in
            challenges.
          </p>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <span
            class="px-2.5 py-1 rounded-full text-xs font-medium border inline-flex items-center gap-1.5"
            role="status"
            aria-live="polite"
            [ngClass]="{
              'bg-emerald-950/60 border-emerald-700/70 text-emerald-300':
                vnc.vncConnection() === 'connected',
              'bg-sky-950/60 border-sky-700/70 text-sky-300':
                vnc.vncConnection() === 'connecting' || vnc.vncConnection() === 'reconnecting',
              'bg-rose-950/60 border-rose-800/70 text-rose-300': vnc.vncConnection() === 'error',
              'bg-slate-900 border-slate-800 text-slate-300':
                vnc.vncConnection() === 'idle' || vnc.vncConnection() === 'disconnected',
            }"
          >
            <app-icon
              [name]="vnc.vncConnection() === 'connected' ? 'wifi' : 'wifi-off'"
              className="w-3.5 h-3.5"
            ></app-icon>
            <span>{{ vnc.vncConnectionLabel() }}</span>
          </span>

          <button
            *ngIf="vnc.vncConnection() !== 'connected' && vnc.vncConnection() !== 'connecting'"
            type="button"
            (click)="vnc.connectOrReconnect()"
            class="px-3.5 py-1.5 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="play" className="w-3.5 h-3.5"></app-icon>
            <span>{{ vnc.vncConnection() === 'error' ? 'Reconnect' : 'Connect' }}</span>
          </button>

          <button
            *ngIf="vnc.vncConnection() === 'connected' || vnc.vncConnection() === 'reconnecting'"
            type="button"
            (click)="vnc.connectOrReconnect()"
            class="px-3 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="refresh-cw" className="w-3.5 h-3.5"></app-icon>
            <span>Reconnect</span>
          </button>

          <button
            *ngIf="
              vnc.vncConnection() === 'connected' ||
              vnc.vncConnection() === 'connecting' ||
              vnc.vncConnection() === 'reconnecting'
            "
            type="button"
            (click)="vnc.disconnectRfb()"
            class="px-3 py-1.5 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="x" className="w-3.5 h-3.5"></app-icon>
            <span>Disconnect</span>
          </button>
        </div>
      </div>

      <!-- Main Workspace: Canvas + Side Action Rail -->
      <div class="grid grid-cols-1 xl:grid-cols-4 gap-4 items-start">
        <!-- VNC Display Canvas -->
        <div
          class="xl:col-span-3 rounded-2xl bg-slate-950 border border-slate-800 overflow-hidden flex flex-col"
        >
          <!-- Viewport Toolbar -->
          <div
            class="px-4 py-2.5 bg-slate-900/90 border-b border-slate-800 flex flex-wrap items-center justify-between gap-2 text-xs"
          >
            <div class="flex items-center gap-2">
              <button
                type="button"
                (click)="vnc.setVncMode('fit')"
                [attr.aria-pressed]="vnc.vncMode() === 'fit'"
                class="px-2.5 py-1 rounded-lg border text-xs font-medium transition"
                [ngClass]="
                  vnc.vncMode() === 'fit'
                    ? 'bg-slate-100 text-slate-950 border-slate-100'
                    : 'bg-slate-950 text-slate-300 border-slate-800 hover:border-slate-700'
                "
              >
                Fit Viewport
              </button>
              <button
                type="button"
                (click)="vnc.setVncMode('pan')"
                [attr.aria-pressed]="vnc.vncMode() === 'pan'"
                class="px-2.5 py-1 rounded-lg border text-xs font-medium transition"
                [ngClass]="
                  vnc.vncMode() === 'pan'
                    ? 'bg-slate-100 text-slate-950 border-slate-100'
                    : 'bg-slate-950 text-slate-300 border-slate-800 hover:border-slate-700'
                "
              >
                1:1 Pan
              </button>
              <button
                type="button"
                (click)="vnc.focusRemote()"
                [disabled]="!vnc.vncInputEnabled()"
                class="px-2.5 py-1 rounded-lg bg-slate-950 border border-slate-800 text-slate-300 hover:text-white disabled:opacity-40 transition"
              >
                Focus
              </button>
              <button
                type="button"
                (click)="vnc.sendRemotePage('up')"
                [disabled]="!vnc.vncInputEnabled()"
                class="px-2.5 py-1 rounded-lg bg-slate-950 border border-slate-800 text-slate-300 hover:text-white disabled:opacity-40 transition"
              >
                Page Up
              </button>
              <button
                type="button"
                (click)="vnc.sendRemotePage('down')"
                [disabled]="!vnc.vncInputEnabled()"
                class="px-2.5 py-1 rounded-lg bg-slate-950 border border-slate-800 text-slate-300 hover:text-white disabled:opacity-40 transition"
              >
                Page Down
              </button>
            </div>
            <span class="text-[11px] font-mono text-slate-400">
              {{ vnc.takeoverLeaseLabel() }}
            </span>
          </div>

          <!-- Canvas Container -->
          <div
            class="relative w-full h-[55dvh] min-h-[340px] max-h-[680px] bg-black overflow-hidden"
          >
            <div
              #vncTarget
              class="w-full h-full"
              aria-label="Remote browser display"
              [attr.data-pointer-enabled]="vnc.vncInputEnabled()"
              (pointerdown)="vnc.onPointerDown()"
            ></div>

            <!-- Idle / Disconnected / Error Empty Overlay -->
            <div
              *ngIf="vnc.vncConnection() !== 'connected'"
              class="absolute inset-0 flex flex-col items-center justify-center p-6 text-center bg-slate-950/90 backdrop-blur-sm"
            >
              <div
                class="w-12 h-12 rounded-2xl border flex items-center justify-center mb-3"
                [ngClass]="
                  vnc.vncConnection() === 'error'
                    ? 'bg-rose-950/60 border-rose-800/70 text-rose-400'
                    : 'bg-slate-900 border-slate-800 text-slate-400'
                "
              >
                <app-icon
                  [name]="vnc.vncConnection() === 'error' ? 'alert-triangle' : 'monitor'"
                  className="w-6 h-6"
                ></app-icon>
              </div>
              <h2 class="text-sm font-semibold text-slate-100">{{ vnc.vncConnectionLabel() }}</h2>
              <p class="text-xs text-slate-400 mt-1.5 max-w-md leading-relaxed">
                {{ vnc.vncTakeoverHint() }}
              </p>
              <div class="mt-4 flex flex-wrap items-center justify-center gap-2">
                <button
                  type="button"
                  (click)="vnc.connectOrReconnect()"
                  [disabled]="vnc.vncConnection() === 'connecting'"
                  class="px-4 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition"
                >
                  <app-icon name="play" className="w-3.5 h-3.5"></app-icon>
                  <span>
                    {{
                      vnc.vncConnection() === 'connecting'
                        ? 'Connecting...'
                        : vnc.vncConnection() === 'error'
                          ? 'Retry Connection'
                          : 'Connect to Live Display'
                    }}
                  </span>
                </button>
                <button
                  type="button"
                  (click)="vnc.refreshTakeoverStatus()"
                  class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition"
                >
                  Refresh Lease Status
                </button>
              </div>
            </div>
          </div>

          <!-- Remote Text Input Strip -->
          <div
            class="p-3 bg-slate-900/90 border-t border-slate-800 flex flex-wrap items-center gap-2"
          >
            <label for="live-remote-input" class="sr-only">Send text to remote browser</label>
            <input
              id="live-remote-input"
              type="text"
              [ngModel]="vnc.vncInputText()"
              (ngModelChange)="vnc.vncInputText.set($event)"
              (keydown.enter)="vnc.pasteTextToRemote()"
              [disabled]="!vnc.vncInputEnabled()"
              placeholder="Claim control to type or paste into the remote browser..."
              class="flex-1 min-w-[12rem] rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 placeholder:text-slate-400 disabled:opacity-40 focus:outline-none focus:border-slate-600"
            />
            <button
              type="button"
              (click)="vnc.pasteTextToRemote()"
              [disabled]="!vnc.vncInputEnabled() || !vnc.vncInputText()"
              class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-semibold disabled:opacity-40 transition"
            >
              Send Text
            </button>
            <button
              type="button"
              (click)="vnc.sendRemoteEnter()"
              [disabled]="!vnc.vncInputEnabled()"
              class="px-3 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium disabled:opacity-40 transition"
            >
              Enter
            </button>
          </div>
        </div>

        <!-- Takeover & Auth Action Rail beside Canvas -->
        <aside class="space-y-4">
          <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4 space-y-3">
            <div class="flex items-center justify-between">
              <h2 class="text-xs font-semibold uppercase tracking-wider text-slate-400">
                Operator Takeover
              </h2>
              <button
                type="button"
                (click)="vnc.refreshTakeoverStatus()"
                class="text-[11px] text-slate-400 hover:text-slate-100 transition"
                title="Refresh lease status"
              >
                Refresh
              </button>
            </div>

            <div class="rounded-xl bg-slate-950/80 border border-slate-800 p-3 space-y-1">
              <div class="text-xs font-semibold text-slate-100">{{ vnc.takeoverLeaseLabel() }}</div>
              <p class="text-[11px] text-slate-400 leading-relaxed">{{ vnc.vncTakeoverHint() }}</p>
            </div>

            <div class="space-y-2">
              <button
                *ngIf="!vnc.takeoverStatus()?.is_takeover_active"
                type="button"
                (click)="vnc.claimTakeover()"
                [disabled]="vnc.isClaimingTakeover()"
                class="w-full py-2 px-3 rounded-xl bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white text-xs font-semibold transition"
              >
                {{ vnc.isClaimingTakeover() ? 'Claiming Control...' : 'Claim Interactive Control' }}
              </button>

              <button
                *ngIf="vnc.takeoverStatusUnknown()"
                type="button"
                (click)="vnc.refreshTakeoverStatus()"
                class="w-full py-2 px-3 rounded-xl bg-amber-600 hover:bg-amber-500 text-slate-950 text-xs font-semibold transition"
              >
                Reverify Lease
              </button>

              <button
                type="button"
                (click)="vnc.resumeFromTakeover()"
                [disabled]="vnc.isResumingTakeover() || !vnc.takeoverOwnerActionEnabled()"
                class="w-full py-2 px-3 rounded-xl bg-emerald-600/20 hover:bg-emerald-600/30 border border-emerald-500/40 text-emerald-200 text-xs font-semibold disabled:opacity-40 transition"
              >
                {{ vnc.isResumingTakeover() ? 'Resuming...' : 'Resume Automation Safely' }}
              </button>

              <button
                type="button"
                (click)="vnc.releaseTakeover()"
                [disabled]="vnc.isReleasingTakeover() || !vnc.takeoverOwnerActionEnabled()"
                class="w-full py-2 px-3 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium disabled:opacity-40 transition"
              >
                {{ vnc.isReleasingTakeover() ? 'Releasing...' : 'Release Control (Keep Paused)' }}
              </button>
            </div>
          </div>

          <!-- Auth Challenge & Reopen Auth Card -->
          <div class="rounded-2xl bg-slate-900/90 border border-slate-800 p-4 space-y-3">
            <h2 class="text-xs font-semibold uppercase tracking-wider text-slate-400">
              Authentication Recovery
            </h2>
            <p class="text-[11px] text-slate-400 leading-relaxed">
              When a job pauses for sign-in or MFA, complete login in the display or submit a
              verification code below.
            </p>

            <div class="flex gap-2">
              <input
                type="text"
                [ngModel]="state.verificationCodeInput()"
                (ngModelChange)="state.verificationCodeInput.set($event)"
                placeholder="MFA / Email OTP code"
                aria-label="Verification code"
                class="flex-1 min-w-0 rounded-xl bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-100 placeholder:text-slate-600 focus:outline-none focus:border-slate-600"
              />
              <button
                type="button"
                (click)="state.submitVerificationCode()"
                [disabled]="!state.verificationCodeInput().trim()"
                class="px-3 py-1.5 rounded-xl bg-amber-500 hover:bg-amber-400 disabled:opacity-40 text-slate-950 text-xs font-semibold transition shrink-0"
              >
                Submit
              </button>
            </div>

            <button
              type="button"
              (click)="vnc.reopenAuthSession()"
              [disabled]="vnc.isReopeningAuth()"
              class="w-full py-2 px-3 rounded-xl bg-slate-800 hover:bg-slate-700 border border-slate-700 text-slate-200 text-xs font-medium transition disabled:opacity-50"
            >
              {{ vnc.isReopeningAuth() ? 'Requesting Auth Session...' : 'Reopen Auth Session' }}
            </button>

            <div
              *ngIf="vnc.reopenAuthNotice()"
              class="rounded-xl bg-amber-950/30 border border-amber-800/60 p-2.5 text-[11px] text-amber-200 leading-relaxed"
            >
              {{ vnc.reopenAuthNotice() }}
            </div>

            <button
              type="button"
              (click)="goToAccounts()"
              class="w-full py-1.5 px-3 rounded-xl bg-slate-950 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
            >
              Open Accounts &amp; Auth
            </button>
          </div>
        </aside>
      </div>
    </div>
  `,
})
export class LiveViewComponent implements OnInit, OnDestroy {
  readonly state = inject(DashboardStateService);
  readonly vnc = inject(TakeoverVncService);
  private router = inject(Router);

  @ViewChild('vncTarget')
  set vncTargetRef(ref: ElementRef<HTMLDivElement> | undefined) {
    this.vnc.attachTarget(ref);
  }

  ngOnInit(): void {
    // Activate takeover status polling without forcing an auto-connect error loop
    // if no local VNC runtime is running; user can click Connect explicitly or
    // auto-connect starts when a takeover job is active.
    const autoConnect = Boolean(
      this.vnc.activeTakeoverJobId() || this.state.automationStatus()?.browser_active,
    );
    this.vnc.activate(this.vnc.activeTakeoverJobId() || undefined, autoConnect);
  }

  ngOnDestroy(): void {
    this.vnc.deactivate();
  }

  goToAccounts(): void {
    void this.router.navigate(['/accounts']);
  }
}
