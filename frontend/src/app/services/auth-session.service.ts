import { Injectable, computed, inject, signal } from '@angular/core';
import type { HttpErrorResponse, HttpInterceptorFn } from '@angular/common/http';
import { catchError, throwError } from 'rxjs';
import type { AuthSessionStatus, SessionLogoutResponse } from '../models/types';
import { ApiService } from './api.service';

export type DashboardSessionState = 'checking' | 'active' | 'expired' | 'signed_out' | 'forbidden';

const AUTH_SYNC_CHANNEL = 'job_applier_auth_session';
const AUTH_SYNC_STORAGE_KEY = 'job_applier_auth_sync_event';
const LOCAL_SIGNED_OUT_STORAGE_KEY = 'job_applier_local_signed_out';

/**
 * Validates that a redirect target is a strictly safe relative path on the same origin.
 * Rejects external schemes, protocol-relative URLs (//evil.test), backslashes, and
 * whitespace/control characters such as /<tab>/evil.test.
 */
export function isSafeRelativeRedirect(url: string | null | undefined): boolean {
  if (!url || typeof url !== 'string') return false;
  if (!url.startsWith('/')) return false;
  // Reject any ASCII control character or whitespace (catches \t, \r, \n, \0, spaces).
  if (url.startsWith('//') || url.includes('\\') || /[\u0000-\u0020\u007f]/.test(url)) {
    return false;
  }
  try {
    const sentinel = 'http://local.invalid';
    const parsed = new URL(url, sentinel);
    return parsed.origin === sentinel && parsed.pathname.startsWith('/');
  } catch {
    return false;
  }
}

export function sanitizeRelativeRedirect(url: string | null | undefined, fallback = '/'): string {
  return isSafeRelativeRedirect(url) ? (url as string) : fallback;
}

@Injectable({
  providedIn: 'root',
})
export class AuthSessionService {
  private api = inject(ApiService);
  private channel: BroadcastChannel | null = null;
  private storageListener: ((e: StorageEvent) => void) | null = null;
  private onSessionBlockedCallbacks = new Set<() => void>();
  private onSessionRestoredCallbacks = new Set<() => void>();
  private probingCfStatusZero = false;
  private lastKnownMode: AuthSessionStatus['mode'] | null = null;

  session = signal<AuthSessionStatus | null>(null);
  sessionState = signal<DashboardSessionState>('checking');
  authErrorMessage = signal<string | null>(null);
  isSigningOut = signal(false);
  isReauthenticating = signal(false);
  lastSyncNotice = signal<string | null>(null);

  isSessionBlocked = computed(() => {
    const state = this.sessionState();
    return state === 'expired' || state === 'signed_out' || state === 'forbidden';
  });

  identityLabel = computed(() => {
    if (this.isSessionBlocked()) return 'Signed out';
    const s = this.session();
    if (!s) return 'Checking session...';
    if (s.mode === 'local') return s.identity || 'Local Operator';
    return s.identity || 'Authenticated User';
  });

  modeLabel = computed(() => {
    const s = this.session();
    if (!s) return 'Verifying';
    return s.mode === 'cloudflare_access' ? 'Cloudflare Access' : 'Local Session';
  });

  constructor() {
    this.initMultiTabSync();
  }

  private readLocalSignedOut(): boolean {
    if (typeof window === 'undefined') return false;
    try {
      return localStorage.getItem(LOCAL_SIGNED_OUT_STORAGE_KEY) === '1';
    } catch {
      return false;
    }
  }

  private writeLocalSignedOut(signedOut: boolean): void {
    if (typeof window === 'undefined') return;
    try {
      if (signedOut) {
        localStorage.setItem(LOCAL_SIGNED_OUT_STORAGE_KEY, '1');
      } else {
        localStorage.removeItem(LOCAL_SIGNED_OUT_STORAGE_KEY);
      }
    } catch {
      // ignore storage errors
    }
  }

  hasPendingLocalSignOut(): boolean {
    return this.readLocalSignedOut();
  }

  private initMultiTabSync(): void {
    if (typeof window === 'undefined') return;
    if ('BroadcastChannel' in window) {
      try {
        this.channel = new BroadcastChannel(AUTH_SYNC_CHANNEL);
        this.channel.onmessage = (event) => {
          this.handleRemoteSyncMessage(event.data?.type);
        };
      } catch {
        this.channel = null;
      }
    }
    this.storageListener = (event: StorageEvent) => {
      if (event.key !== AUTH_SYNC_STORAGE_KEY || !event.newValue) return;
      try {
        const parsed = JSON.parse(event.newValue) as { type?: string };
        this.handleRemoteSyncMessage(parsed.type);
      } catch {
        // ignore malformed storage payloads
      }
    };
    window.addEventListener('storage', this.storageListener);
  }

  private broadcastSync(type: 'signed_out' | 'expired' | 'restored'): void {
    try {
      this.channel?.postMessage({ type, ts: Date.now() });
    } catch {
      // ignore broadcast errors
    }
    try {
      localStorage.setItem(AUTH_SYNC_STORAGE_KEY, JSON.stringify({ type, ts: Date.now() }));
    } catch {
      // ignore storage errors
    }
  }

  private handleRemoteSyncMessage(type: string | undefined): void {
    if (type === 'signed_out') {
      this.session.set(null);
      this.sessionState.set('signed_out');
      this.authErrorMessage.set('You signed out in another tab.');
      this.lastSyncNotice.set('Signed out across tabs');
      this.notifyBlocked();
    } else if (type === 'expired') {
      this.session.set(null);
      this.sessionState.set('expired');
      this.authErrorMessage.set('Your dashboard session expired in another tab.');
      this.lastSyncNotice.set('Session expiry synced across tabs');
      this.notifyBlocked();
    } else if (type === 'restored') {
      this.writeLocalSignedOut(false);
      this.lastSyncNotice.set('Session restored in another tab');
      this.refreshSession(false);
    }
  }

  onSessionBlocked(cb: () => void): () => void {
    this.onSessionBlockedCallbacks.add(cb);
    return () => this.onSessionBlockedCallbacks.delete(cb);
  }

  onSessionRestored(cb: () => void): () => void {
    this.onSessionRestoredCallbacks.add(cb);
    return () => this.onSessionRestoredCallbacks.delete(cb);
  }

  private notifyBlocked(): void {
    for (const cb of this.onSessionBlockedCallbacks) {
      try {
        cb();
      } catch {
        // ignore callback errors
      }
    }
  }

  private notifyRestored(): void {
    for (const cb of this.onSessionRestoredCallbacks) {
      try {
        cb();
      } catch {
        // ignore callback errors
      }
    }
  }

  private applySessionStatus(
    status: AuthSessionStatus,
    broadcastOnRestore: boolean,
    clearLocalSignOut = false,
  ): void {
    const wasBlocked = this.isSessionBlocked();
    const wasPendingLocalSignOut = this.readLocalSignedOut();
    this.lastKnownMode = status.mode;
    if (status.mode !== 'local' || clearLocalSignOut) {
      this.writeLocalSignedOut(false);
    }
    const stayLocallySignedOut =
      status.mode === 'local' &&
      (!status.authenticated || (!clearLocalSignOut && wasPendingLocalSignOut));
    if (stayLocallySignedOut) {
      this.writeLocalSignedOut(true);
      this.session.set(null);
      this.sessionState.set('signed_out');
      this.authErrorMessage.set('Local dashboard session signed out. Sign back in when ready.');
    } else if (status.authenticated) {
      this.session.set(status);
      this.sessionState.set('active');
      this.authErrorMessage.set(null);
    } else {
      this.session.set(status);
      this.sessionState.set('expired');
      this.authErrorMessage.set('Dashboard session is not authenticated.');
    }
    this.isReauthenticating.set(false);
    const isNowActive = this.sessionState() === 'active';
    if (isNowActive && (wasBlocked || wasPendingLocalSignOut)) {
      if (broadcastOnRestore && wasBlocked) this.broadcastSync('restored');
      this.notifyRestored();
    } else if (!isNowActive && !wasBlocked) {
      this.notifyBlocked();
    }
  }

  refreshSession(broadcastOnRestore = true): void {
    this.isReauthenticating.set(true);
    this.api.getAuthSession().subscribe({
      next: (status) => this.applySessionStatus(status, broadcastOnRestore),
      error: (err: HttpErrorResponse) => {
        this.isReauthenticating.set(false);
        if (err?.status === 401 || err?.status === 403) {
          this.writeLocalSignedOut(false);
          if (this.lastKnownMode === 'local') this.lastKnownMode = null;
        }
        if (
          err?.status === 0 &&
          (this.session()?.mode ?? this.lastKnownMode) === 'cloudflare_access'
        ) {
          this.markSessionExpired(
            'Your edge authentication session may have expired (browser blocked a cross-origin login redirect). Re-authenticate to continue.',
          );
          return;
        }
        if (err?.status === 0 && this.readLocalSignedOut() && this.lastKnownMode === null) {
          this.markSessionExpired(
            'Unable to verify dashboard session. Re-authenticate to continue.',
          );
          return;
        }
        this.handleHttpAuthError(err);
      },
    });
  }

  markSessionExpired(reason?: string): void {
    if (this.sessionState() === 'expired' || this.sessionState() === 'signed_out') return;
    this.session.set(null);
    this.sessionState.set('expired');
    this.authErrorMessage.set(
      reason || 'Your session expired. Re-authenticate to resume live updates.',
    );
    this.broadcastSync('expired');
    this.notifyBlocked();
  }

  handleHttpAuthError(err: HttpErrorResponse, requestUrl = ''): void {
    const status = err?.status ?? 0;
    const detail =
      typeof err?.error?.detail === 'string'
        ? err.error.detail
        : typeof err?.message === 'string'
          ? err.message
          : '';
    const detailLower = detail.toLowerCase();

    if (status === 401) {
      this.markSessionExpired(detail || 'Authentication required. Your session has expired.');
      return;
    }

    if (
      status === 403 &&
      (detailLower.includes('access jwt') ||
        detailLower.includes('cloudflare access') ||
        detailLower.includes('allowlist') ||
        detailLower.includes('expired'))
    ) {
      this.session.set(null);
      this.sessionState.set(detailLower.includes('expired') ? 'expired' : 'forbidden');
      this.authErrorMessage.set(
        detail ||
          'Access denied by edge authentication policy. Re-authenticate with an authorized identity.',
      );
      this.broadcastSync('expired');
      this.notifyBlocked();
      return;
    }

    // Cloudflare Access can return a 302 redirect to the IdP login page, which XHR/fetch
    // surfaces as status 0 because of CORS. Probe /api/auth/session once to distinguish
    // an expired edge session from a transient network drop.
    if (
      status === 0 &&
      !this.probingCfStatusZero &&
      !this.isSessionBlocked() &&
      this.session()?.mode === 'cloudflare_access' &&
      !requestUrl.includes('/api/auth/session')
    ) {
      this.probingCfStatusZero = true;
      this.api.getAuthSession().subscribe({
        next: (s) => {
          this.probingCfStatusZero = false;
          if (!s.authenticated) {
            this.markSessionExpired('Edge session is no longer authenticated.');
          }
        },
        error: (probeErr: HttpErrorResponse) => {
          this.probingCfStatusZero = false;
          if (probeErr?.status === 0 || probeErr?.status === 401 || probeErr?.status === 403) {
            this.markSessionExpired(
              'Your edge authentication session may have expired (redirect blocked by browser). Re-authenticate to continue.',
            );
          }
        },
      });
    }
  }

  signOut(onDone?: (res: SessionLogoutResponse) => void, onError?: (msg: string) => void): void {
    if (this.isSigningOut()) return;
    this.isSigningOut.set(true);
    this.api.logoutDashboardSession().subscribe({
      next: (res) => {
        this.isSigningOut.set(false);
        this.lastKnownMode = res.mode;
        if (res.mode === 'local') this.writeLocalSignedOut(true);
        this.session.set(null);
        this.sessionState.set('signed_out');
        this.authErrorMessage.set(
          res.mode === 'cloudflare_access'
            ? 'You have been signed out. Re-authenticate through Cloudflare Access to continue.'
            : 'Local dashboard session signed out. Sign back in when ready.',
        );
        this.broadcastSync('signed_out');
        this.notifyBlocked();
        onDone?.(res);

        if (
          res.mode === 'cloudflare_access' &&
          typeof window !== 'undefined' &&
          isSafeRelativeRedirect(res.redirect_url) &&
          res.redirect_url !== '/'
        ) {
          window.location.assign(res.redirect_url);
        }
      },
      error: (err: HttpErrorResponse) => {
        this.isSigningOut.set(false);
        const msg =
          typeof err?.error?.detail === 'string'
            ? err.error.detail
            : 'Unable to complete dashboard sign-out.';
        onError?.(msg);
      },
    });
  }

  reauthenticate(returnPath?: string): void {
    const safeTarget = sanitizeRelativeRedirect(returnPath, '/');
    const mode = this.session()?.mode ?? this.lastKnownMode;
    if (mode !== 'local' && typeof window !== 'undefined') {
      window.location.assign(this.api.resolveUrl(safeTarget));
      return;
    }
    if (mode === 'local' && this.sessionState() === 'signed_out') {
      this.isReauthenticating.set(true);
      this.api.restoreLocalSession().subscribe({
        next: (status) => this.applySessionStatus(status, true, true),
        error: (err: HttpErrorResponse) => {
          this.isReauthenticating.set(false);
          const status = err?.status ?? 0;
          if (status === 404) {
            this.writeLocalSignedOut(false);
            this.lastKnownMode = null;
            this.refreshSession(true);
            return;
          }
          if (status === 401 || status === 403 || status === 0) {
            this.writeLocalSignedOut(false);
            this.lastKnownMode = null;
            if (typeof window !== 'undefined') {
              window.location.assign(this.api.resolveUrl(safeTarget));
              return;
            }
          }
          this.handleHttpAuthError(err);
        },
      });
      return;
    }
    this.refreshSession(true);
  }

  destroy(): void {
    if (this.channel) {
      this.channel.close();
      this.channel = null;
    }
    if (this.storageListener && typeof window !== 'undefined') {
      window.removeEventListener('storage', this.storageListener);
      this.storageListener = null;
    }
  }
}

/**
 * Intercepts HTTP 401, Access-JWT 403, and Cloudflare-Access redirect status 0 responses
 * globally so background polling stops immediately on expired sessions.
 */
export const authSessionInterceptor: HttpInterceptorFn = (req, next) => {
  const authSession = inject(AuthSessionService);
  return next(req).pipe(
    catchError((err: HttpErrorResponse) => {
      if (err && (err.status === 401 || err.status === 403 || err.status === 0)) {
        authSession.handleHttpAuthError(err, req.url);
      }
      return throwError(() => err);
    }),
  );
};
