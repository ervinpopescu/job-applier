import { Injectable, inject, signal, type ElementRef } from '@angular/core';
import { firstValueFrom } from 'rxjs';
import { classifyHttpError, type TakeoverStatus } from '../models/types';
import { ApiService } from './api.service';
import { VncClientService, type RfbConnectionEvent, type RfbLike } from './vnc-client.service';

const XK_RETURN = 0xff0d;
const XK_PAGE_UP = 0xff55;
const XK_PAGE_DOWN = 0xff56;
const VNC_RETRY_DELAYS_MS = [1000, 2000, 5000];

export type VncConnectionState =
  'idle' | 'connecting' | 'connected' | 'reconnecting' | 'disconnected' | 'error';

export type ToastCallback = (
  message: string,
  type: 'success' | 'error' | 'info' | 'warning',
) => void;

@Injectable({
  providedIn: 'root',
})
export class TakeoverVncService {
  private api = inject(ApiService);
  private vncClient = inject(VncClientService);

  active = signal(false);
  takeoverStatus = signal<TakeoverStatus | null>(null);
  takeoverCountdown = signal(0);
  isClaimingTakeover = signal(false);
  isReleasingTakeover = signal(false);
  isResumingTakeover = signal(false);
  isReopeningAuth = signal(false);
  activeTakeoverJobId = signal<string | null>(null);
  takeoverStatusUnknown = signal(false);
  takeoverStatusError = signal<string | null>(null);

  vncMode = signal<'pan' | 'fit'>('fit');
  vncModeManuallySelected = signal(false);
  vncConnection = signal<VncConnectionState>('idle');
  vncError = signal<string | null>(null);
  vncClaimError = signal<string | null>(null);
  vncRetryCount = signal(0);
  vncInputText = signal('');
  reopenAuthNotice = signal<string | null>(null);

  private target?: ElementRef<HTMLDivElement>;
  private rfb?: RfbLike;
  private retryTimerId: ReturnType<typeof setTimeout> | null = null;
  private countdownTimerId: ReturnType<typeof setInterval> | null = null;
  private renewTimerId: ReturnType<typeof setInterval> | null = null;
  private pollTimerId: ReturnType<typeof setInterval> | null = null;

  private intentionalDisconnect = false;
  private securityFailure = false;
  private credentials: { password: string } | null = null;
  private credentialsRequest: Promise<{ password: string }> | null = null;
  private connecting = false;
  private inputRevoked = false;
  private epoch = 0;
  private statusRequest = 0;
  private renewRequest = 0;
  private toastCallback?: ToastCallback;
  private onStateChanged?: () => void;

  configureCallbacks(onToast: ToastCallback, onStateChanged?: () => void): void {
    this.toastCallback = onToast;
    this.onStateChanged = onStateChanged;
  }

  private emitToast(message: string, type: 'success' | 'error' | 'info' | 'warning'): void {
    this.toastCallback?.(message, type);
  }

  attachTarget(ref: ElementRef<HTMLDivElement> | undefined): void {
    this.target = ref;
    if (ref && this.active() && !this.intentionalDisconnect) {
      void this.connectRfb();
    }
  }

  detachTarget(): void {
    this.disconnectRfb();
    this.target = undefined;
  }

  activate(jobId?: string, autoConnect = true): void {
    if (jobId) this.activeTakeoverJobId.set(jobId);
    this.active.set(true);
    this.intentionalDisconnect = !autoConnect;
    this.reopenAuthNotice.set(null);
    this.vncClaimError.set(null);
    this.vncError.set(null);
    this.takeoverStatusUnknown.set(false);
    this.takeoverStatusError.set(null);
    this.inputRevoked = false;
    this.epoch += 1;
    this.statusRequest += 1;
    this.renewRequest += 1;
    if (!this.vncModeManuallySelected()) this.vncMode.set('fit');
    if (!autoConnect) this.vncConnection.set('idle');

    this.refreshTakeoverStatus();
    this.startStatusPolling();
    if (autoConnect && this.target) {
      void this.connectRfb();
    }
  }

  deactivate(): void {
    this.active.set(false);
    this.activeTakeoverJobId.set(null);
    this.isClaimingTakeover.set(false);
    this.isReleasingTakeover.set(false);
    this.isResumingTakeover.set(false);
    this.isReopeningAuth.set(false);
    this.epoch += 1;
    this.statusRequest += 1;
    this.renewRequest += 1;
    this.stopStatusPolling();
    this.stopTakeoverTimer();
    this.stopTakeoverRenewal();
    this.disconnectRfb();
  }

  private startStatusPolling(): void {
    this.stopStatusPolling();
    this.pollTimerId = setInterval(() => {
      if (this.active()) this.refreshTakeoverStatus();
    }, 5000);
  }

  private stopStatusPolling(): void {
    if (this.pollTimerId) {
      clearInterval(this.pollTimerId);
      this.pollTimerId = null;
    }
  }

  private takeoverSecondsUntil(expiresAt: string | null | undefined): number | null {
    if (!expiresAt) return null;
    const value = expiresAt.trim();
    if (!value) return null;
    const hasExplicitTimezone = /(?:Z|[+-]\d{2}(?::?\d{2})?)$/i.test(value);
    const normalized = hasExplicitTimezone ? value : `${value.replace(' ', 'T')}Z`;
    const expires = Date.parse(normalized);
    if (!Number.isFinite(expires)) return null;
    return Math.max(0, Math.ceil((expires - Date.now()) / 1000));
  }

  private formatTakeoverSeconds(seconds: number): string {
    const minutes = Math.floor(seconds / 60);
    const remainder = seconds % 60;
    return `${minutes}:${remainder.toString().padStart(2, '0')}`;
  }

  private syncTakeoverCountdown(status: TakeoverStatus): number | null {
    const remaining = this.takeoverSecondsUntil(status.expires_at);
    if (remaining !== null) this.takeoverCountdown.set(remaining);
    return remaining;
  }

  takeoverLeaseLabel(): string {
    const status = this.takeoverStatus();
    if (!status?.is_takeover_active) return 'Control inactive (read-only)';
    if (this.takeoverStatusUnknown()) {
      const remaining = this.takeoverSecondsUntil(status.expires_at);
      const expiry =
        remaining === null ? '' : ` - last known expiry ${this.formatTakeoverSeconds(remaining)}`;
      return `Lease status unavailable${expiry}`;
    }
    const serverRemaining = this.takeoverSecondsUntil(status.expires_at);
    const remaining =
      serverRemaining ?? (status.is_current_owner ? this.takeoverCountdown() : null);
    const expiry =
      remaining === null ? '' : ` - expires in ${this.formatTakeoverSeconds(remaining)}`;
    if (!status.is_current_owner) return `Another operator controls this session${expiry}`;
    return `Your control${expiry}`;
  }

  vncConnectionLabel(): string {
    switch (this.vncConnection()) {
      case 'connecting':
        return 'Connecting';
      case 'connected':
        if (!this.takeoverStatus()?.is_takeover_active) {
          return 'Connected (Read-only)';
        }
        return this.takeoverStatus()?.is_current_owner
          ? 'Connected (Interactive)'
          : 'Connected (Read-only: another owner)';
      case 'reconnecting':
        return `Reconnecting (${this.vncRetryCount()}/3)`;
      case 'disconnected':
        return 'Disconnected';
      case 'error':
        return 'Connection error';
      default:
        return 'Idle';
    }
  }

  vncTakeoverHint(): string {
    if (this.isClaimingTakeover()) return 'Claiming operator control...';
    if (this.takeoverStatusUnknown()) {
      return (
        this.takeoverStatusError() || 'Lease verification unavailable. Reverify access and retry.'
      );
    }
    if (this.vncClaimError()) return this.vncClaimError() as string;
    if (this.vncConnection() === 'error') {
      return this.vncError() || 'Unable to connect to remote browser display. Retry when ready.';
    }
    if (this.vncConnection() === 'disconnected') {
      return this.vncError() || 'Viewer disconnected. Click Connect to open the live stream.';
    }
    if (this.vncConnection() === 'idle') {
      return 'Viewer is idle. Click Connect to view the live automation browser.';
    }
    if (this.vncConnection() === 'reconnecting') return 'Reconnecting to the remote browser...';
    if (this.vncConnection() === 'connecting') return 'Connecting to the remote browser...';
    const status = this.takeoverStatus();
    if (!status?.is_takeover_active) {
      return 'Read-only view active. Claim Control to click, scroll, or type in the remote browser.';
    }
    if (!status.is_current_owner) {
      return 'Read-only: another operator holds the active takeover lease.';
    }
    return 'Interactive control active. Use Fit Overview or 1:1 Pan, or send text from the control bar.';
  }

  takeoverOwnerActionEnabled(): boolean {
    return (
      !this.takeoverStatusUnknown() &&
      !this.inputRevoked &&
      this.takeoverStatus()?.is_takeover_active === true &&
      this.takeoverStatus()?.is_current_owner === true
    );
  }

  vncInputEnabled(): boolean {
    return this.vncConnection() === 'connected' && this.takeoverOwnerActionEnabled();
  }

  websocketUrl(): string {
    const path = this.api.resolveUrl('/browser/websockify');
    const base = typeof window === 'undefined' ? 'http://localhost' : window.location.origin;
    const url = new URL(path, base);
    url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
    return url.toString();
  }

  private setVncModeProperties(): void {
    if (!this.rfb) return;
    if (this.vncMode() === 'pan') {
      this.rfb.scaleViewport = false;
      this.rfb.clipViewport = true;
      this.rfb.dragViewport = true;
    } else {
      this.rfb.dragViewport = false;
      this.rfb.clipViewport = false;
      this.rfb.scaleViewport = true;
    }
    this.rfb.resizeSession = false;
    this.rfb.focusOnClick = true;
    this.rfb.viewOnly = !this.vncInputEnabled();
  }

  setVncMode(mode: 'pan' | 'fit'): void {
    this.vncModeManuallySelected.set(true);
    this.vncMode.set(mode);
    this.setVncModeProperties();
  }

  onPointerDown(): void {
    if (!this.rfb) return;
    this.rfb.viewOnly = !this.vncInputEnabled();
    if (this.vncInputEnabled()) this.rfb.focus({ preventScroll: true });
  }

  focusRemote(): void {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.focus({ preventScroll: true });
  }

  private clearRetryTimer(): void {
    if (this.retryTimerId) {
      clearTimeout(this.retryTimerId);
      this.retryTimerId = null;
    }
  }

  private scheduleReconnect(): void {
    if (this.intentionalDisconnect || this.securityFailure || !this.active()) return;
    const attempt = this.vncRetryCount();
    if (attempt >= VNC_RETRY_DELAYS_MS.length) {
      this.vncConnection.set('error');
      this.vncError.set('Connection failed after 3 attempts. Click Reconnect to try again.');
      return;
    }
    this.vncRetryCount.set(attempt + 1);
    this.vncConnection.set('reconnecting');
    this.clearRetryTimer();
    this.retryTimerId = setTimeout(() => {
      this.retryTimerId = null;
      void this.connectRfb();
    }, VNC_RETRY_DELAYS_MS[attempt]);
  }

  private onRfbConnect = (): void => {
    this.vncConnection.set('connected');
    this.vncError.set(null);
    this.vncRetryCount.set(0);
    this.setVncModeProperties();
    if (this.vncInputEnabled()) this.rfb?.focus({ preventScroll: true });
  };

  private onRfbDisconnect = (event: RfbConnectionEvent): void => {
    const clean = event instanceof CustomEvent ? Boolean(event.detail?.clean) : false;
    this.rfb = undefined;
    if (this.intentionalDisconnect) {
      this.vncConnection.set('disconnected');
      return;
    }
    if (clean) {
      this.vncConnection.set('disconnected');
      this.vncError.set('Disconnected cleanly. Click Connect when ready.');
      return;
    }
    this.scheduleReconnect();
  };

  private onRfbSecurityFailure = (event: RfbConnectionEvent): void => {
    this.securityFailure = true;
    const detail = event instanceof CustomEvent ? event.detail : undefined;
    this.vncConnection.set('error');
    this.vncError.set(
      detail?.reason || 'Authentication or VNC security failure. Re-authenticate and retry.',
    );
    this.setVncModeProperties();
  };

  async connectRfb(): Promise<void> {
    if (!this.active() || !this.target || this.rfb || this.retryTimerId || this.connecting) {
      return;
    }
    this.connecting = true;
    this.intentionalDisconnect = false;
    this.securityFailure = false;
    this.vncConnection.set(this.vncRetryCount() ? 'reconnecting' : 'connecting');
    this.vncError.set(null);
    try {
      if (!this.credentials) {
        this.credentialsRequest ??= firstValueFrom(this.api.getVncCredentials());
        const creds = await this.credentialsRequest;
        this.credentialsRequest = null;
        if (!creds) throw new Error('VNC credentials are unavailable.');
        if (this.intentionalDisconnect || !this.active() || !this.target) return;
        this.credentials = { password: creds.password };
      }
      if (this.intentionalDisconnect || !this.active() || !this.target) return;
      this.rfb = this.vncClient.create
        ? this.vncClient.create(this.target.nativeElement, this.websocketUrl(), this.credentials)
        : await this.vncClient.createAsync(
            this.target.nativeElement,
            this.websocketUrl(),
            this.credentials,
          );
      if (this.intentionalDisconnect || !this.active() || !this.target) {
        this.rfb?.disconnect();
        this.rfb = undefined;
        return;
      }
      this.rfb.addEventListener('connect', this.onRfbConnect);
      this.rfb.addEventListener('disconnect', this.onRfbDisconnect);
      this.rfb.addEventListener('securityfailure', this.onRfbSecurityFailure);
      this.setVncModeProperties();
    } catch (error) {
      this.credentialsRequest = null;
      this.rfb = undefined;
      this.vncConnection.set('error');
      const classified = classifyHttpError(error);
      this.vncError.set(
        error instanceof Error && !error.message.includes('Http failure')
          ? error.message
          : classified.message || 'Unable to start VNC connection.',
      );
    } finally {
      this.connecting = false;
    }
  }

  disconnectRfb(): void {
    this.intentionalDisconnect = true;
    this.clearRetryTimer();
    const client = this.rfb;
    this.rfb = undefined;
    if (client) {
      client.removeEventListener('connect', this.onRfbConnect);
      client.removeEventListener('disconnect', this.onRfbDisconnect);
      client.removeEventListener('securityfailure', this.onRfbSecurityFailure);
      client.disconnect();
    }
    this.credentials = null;
    this.credentialsRequest = null;
    this.vncConnection.set('disconnected');
  }

  connectOrReconnect(): void {
    if (!this.active()) this.active.set(true);
    if (this.vncConnection() === 'connecting') return;
    this.disconnectRfb();
    this.intentionalDisconnect = false;
    this.securityFailure = false;
    this.vncRetryCount.set(0);
    this.vncError.set(null);
    void this.connectRfb();
  }

  sendRemotePage(direction: 'up' | 'down'): void {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.sendKey(
      direction === 'up' ? XK_PAGE_UP : XK_PAGE_DOWN,
      direction === 'up' ? 'PageUp' : 'PageDown',
    );
  }

  pasteTextToRemote(): void {
    const text = this.vncInputText();
    if (!this.vncInputEnabled() || !this.rfb || !text) return;
    if ([...text].some((ch) => (ch.codePointAt(0) ?? 0) > 0xff)) {
      this.emitToast(
        'Unicode characters cannot be sent safely through the VNC clipboard. Text was kept for editing.',
        'warning',
      );
      return;
    }
    this.rfb.clipboardPasteFrom(text);
    this.vncInputText.set('');
  }

  sendRemoteEnter(): void {
    if (!this.vncInputEnabled() || !this.rfb) return;
    this.rfb.sendKey(XK_RETURN, 'Enter');
    this.rfb.focus({ preventScroll: true });
  }

  private markTakeoverInactive(): void {
    this.inputRevoked = true;
    this.takeoverStatusUnknown.set(false);
    this.takeoverStatusError.set(null);
    this.statusRequest += 1;
    this.stopTakeoverRenewal();
    const current = this.takeoverStatus();
    this.takeoverStatus.set({
      status: 'inactive',
      is_takeover_active: false,
      owner: null,
      expires_at: null,
      is_current_owner: false,
      is_paused: current?.is_paused ?? true,
      is_stopped: current?.is_stopped ?? false,
      read_only: true,
    });
    this.stopTakeoverTimer();
    this.setVncModeProperties();
  }

  private takeoverVerificationError(err: unknown): string {
    const classified = classifyHttpError(err);
    if (classified.category === 'auth') {
      return 'Access/session verification failed. Re-authenticate, then retry lease verification.';
    }
    return 'Lease status temporarily unavailable. Reverify access and retry.';
  }

  refreshTakeoverStatus(): void {
    const epoch = this.epoch;
    const request = ++this.statusRequest;
    this.api.getTakeoverStatus().subscribe({
      next: (status) => {
        if (epoch !== this.epoch || request !== this.statusRequest) return;
        if (this.inputRevoked && !this.takeoverStatusUnknown() && status.is_takeover_active) {
          return;
        }
        this.takeoverStatusUnknown.set(false);
        this.takeoverStatusError.set(null);
        this.takeoverStatus.set(status);
        this.syncTakeoverCountdown(status);
        this.inputRevoked = !status.is_takeover_active;
        this.setVncModeProperties();
        if (status.is_takeover_active) {
          this.startTakeoverTimer();
          if (status.is_current_owner) this.startTakeoverRenewal();
          else this.stopTakeoverRenewal();
        } else {
          this.takeoverCountdown.set(0);
          this.stopTakeoverTimer();
          this.stopTakeoverRenewal();
        }
      },
      error: (err) => {
        if (epoch !== this.epoch || request !== this.statusRequest) return;
        this.takeoverStatusUnknown.set(true);
        this.takeoverStatusError.set(this.takeoverVerificationError(err));
        this.inputRevoked = true;
        this.stopTakeoverRenewal();
        this.setVncModeProperties();
      },
    });
  }

  claimTakeover(): void {
    if (this.isClaimingTakeover()) return;
    this.isClaimingTakeover.set(true);
    this.vncClaimError.set(null);
    const epoch = ++this.epoch;
    this.statusRequest += 1;
    this.api.claimTakeover('operator', 300).subscribe({
      next: (res) => {
        if (epoch !== this.epoch) return;
        this.isClaimingTakeover.set(false);
        this.inputRevoked = false;
        this.takeoverStatusUnknown.set(false);
        this.takeoverStatusError.set(null);
        const claimed: TakeoverStatus = {
          status: 'active',
          is_takeover_active: true,
          owner: res.owner,
          expires_at: res.expires_at,
          is_current_owner: true,
          is_paused: true,
          is_stopped: false,
          read_only: false,
        };
        this.takeoverStatus.set(claimed);
        this.syncTakeoverCountdown(claimed);
        this.setVncModeProperties();
        this.startTakeoverTimer();
        this.startTakeoverRenewal();
        this.emitToast('Operator takeover control claimed.', 'success');
      },
      error: (err) => {
        if (epoch !== this.epoch) return;
        this.isClaimingTakeover.set(false);
        const msg = classifyHttpError(err).message || 'Unable to claim takeover lease.';
        this.vncClaimError.set(msg);
        this.emitToast(msg, 'error');
        this.refreshTakeoverStatus();
      },
    });
  }

  releaseTakeover(): void {
    if (this.isReleasingTakeover() || !this.takeoverOwnerActionEnabled()) return;
    this.isReleasingTakeover.set(true);
    this.epoch += 1;
    this.api.releaseTakeover('operator', false).subscribe({
      next: (res) => {
        this.isReleasingTakeover.set(false);
        this.activeTakeoverJobId.set(null);
        this.markTakeoverInactive();
        this.emitToast(res.message || 'Takeover released. Automation remains paused.', 'info');
        this.onStateChanged?.();
      },
      error: (err) => {
        this.isReleasingTakeover.set(false);
        this.emitToast(classifyHttpError(err).message || 'Failed to release takeover.', 'error');
        this.refreshTakeoverStatus();
      },
    });
  }

  resumeFromTakeover(): void {
    if (this.isResumingTakeover() || !this.takeoverOwnerActionEnabled()) return;
    this.isResumingTakeover.set(true);
    this.epoch += 1;
    this.api.resumeTakeover(this.activeTakeoverJobId() || undefined).subscribe({
      next: (res) => {
        this.isResumingTakeover.set(false);
        this.activeTakeoverJobId.set(null);
        this.markTakeoverInactive();
        this.emitToast(res.message || 'Automation resumed safely.', 'success');
        this.onStateChanged?.();
      },
      error: (err) => {
        this.isResumingTakeover.set(false);
        this.emitToast(
          classifyHttpError(err).message || 'Safe resume check failed. Review browser state.',
          'warning',
        );
        this.refreshTakeoverStatus();
      },
    });
  }

  reopenAuthSession(): void {
    if (this.isReopeningAuth()) return;
    this.isReopeningAuth.set(true);
    this.reopenAuthNotice.set(null);
    this.api.reopenAuthSession(this.activeTakeoverJobId() || undefined).subscribe({
      next: (res) => {
        this.isReopeningAuth.set(false);
        this.emitToast(
          res.message || 'Fresh browser session requested. Waiting for authentication challenge.',
          'info',
        );
      },
      error: (err) => {
        this.isReopeningAuth.set(false);
        const status = (err as { status?: number })?.status;
        if (status === 503) {
          const msg =
            'Direct browser launch from the web server is disabled by the protected runtime boundary. Complete sign-in directly inside the Live View browser or sync cookies from Accounts & Auth.';
          this.reopenAuthNotice.set(msg);
          this.emitToast(msg, 'warning');
          return;
        }
        const msg = classifyHttpError(err).message || 'Unable to reopen authentication session.';
        this.reopenAuthNotice.set(msg);
        this.emitToast(msg, 'error');
      },
    });
  }

  private startTakeoverTimer(): void {
    if (this.countdownTimerId) return;
    this.countdownTimerId = setInterval(() => {
      if (!this.active()) {
        this.stopTakeoverTimer();
        return;
      }
      const status = this.takeoverStatus();
      if (!status?.is_takeover_active) {
        this.stopTakeoverTimer();
        return;
      }
      const remaining = this.takeoverSecondsUntil(status.expires_at);
      if (remaining !== null) {
        this.takeoverCountdown.set(remaining);
        if (remaining <= 0) {
          this.markTakeoverInactive();
        }
      }
    }, 1000);
  }

  private stopTakeoverTimer(): void {
    if (this.countdownTimerId) {
      clearInterval(this.countdownTimerId);
      this.countdownTimerId = null;
    }
  }

  private startTakeoverRenewal(): void {
    if (
      this.renewTimerId ||
      !this.active() ||
      this.takeoverStatusUnknown() ||
      this.inputRevoked ||
      !this.takeoverStatus()?.is_takeover_active ||
      !this.takeoverStatus()?.is_current_owner
    ) {
      return;
    }
    this.renewTimerId = setInterval(() => this.renewTakeoverLease(), 60_000);
  }

  private stopTakeoverRenewal(): void {
    if (this.renewTimerId) {
      clearInterval(this.renewTimerId);
      this.renewTimerId = null;
    }
  }

  private renewTakeoverLease(): void {
    if (
      !this.active() ||
      this.takeoverStatusUnknown() ||
      this.inputRevoked ||
      !this.takeoverStatus()?.is_takeover_active ||
      !this.takeoverStatus()?.is_current_owner
    ) {
      this.stopTakeoverRenewal();
      return;
    }
    const epoch = this.epoch;
    const request = ++this.renewRequest;
    this.api.renewTakeover(300).subscribe({
      next: (res) => {
        if (
          epoch !== this.epoch ||
          request !== this.renewRequest ||
          !this.active() ||
          this.takeoverStatusUnknown() ||
          this.inputRevoked
        ) {
          return;
        }
        const current = this.takeoverStatus();
        if (
          !current?.is_takeover_active ||
          !current.is_current_owner ||
          current.owner !== res.owner
        ) {
          return;
        }
        this.epoch += 1;
        this.statusRequest += 1;
        const renewedStatus = { ...current, expires_at: res.expires_at, read_only: false };
        this.takeoverStatus.set(renewedStatus);
        this.takeoverStatusError.set(null);
        this.syncTakeoverCountdown(renewedStatus);
        this.setVncModeProperties();
      },
      error: (err) => {
        if (epoch !== this.epoch || request !== this.renewRequest) return;
        this.epoch += 1;
        this.inputRevoked = true;
        this.takeoverStatusUnknown.set(true);
        this.takeoverStatusError.set(this.takeoverVerificationError(err));
        this.stopTakeoverRenewal();
        this.setVncModeProperties();
      },
    });
  }
}
