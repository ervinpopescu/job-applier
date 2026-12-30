import { CommonModule } from '@angular/common';
import {
  Component,
  type ElementRef,
  HostListener,
  type OnDestroy,
  type OnInit,
  ViewChild,
  computed,
  inject,
  signal,
} from '@angular/core';
import { NavigationEnd, Router, RouterLink, RouterLinkActive, RouterOutlet } from '@angular/router';
import { type Subscription, filter } from 'rxjs';
import { DashboardOverlaysComponent } from './components/dashboard-overlays.component';
import { IconComponent } from './components/icon.component';
import type { NavSection } from './models/types';
import { AuthSessionService } from './services/auth-session.service';
import { DashboardStateService } from './services/dashboard-state.service';

interface NavItem {
  id: NavSection;
  label: string;
  route: string;
  icon: string;
  shortcut: string;
}

const NAV_ITEMS: NavItem[] = [
  { id: 'overview', label: 'Overview', route: '/overview', icon: 'layers', shortcut: '1' },
  { id: 'scraping', label: 'Scraping', route: '/scraping', icon: 'play-circle', shortcut: '2' },
  { id: 'live-view', label: 'Live View', route: '/live-view', icon: 'monitor', shortcut: '3' },
  { id: 'console', label: 'Console', route: '/console', icon: 'terminal', shortcut: '4' },
  { id: 'metrics', label: 'Metrics', route: '/metrics', icon: 'bar-chart-2', shortcut: '5' },
  { id: 'profile', label: 'Profile', route: '/profile', icon: 'user', shortcut: '6' },
  { id: 'accounts', label: 'Accounts & Auth', route: '/accounts', icon: 'key', shortcut: '7' },
];

@Component({
  selector: 'app-root',
  standalone: true,
  imports: [
    CommonModule,
    RouterOutlet,
    RouterLink,
    RouterLinkActive,
    IconComponent,
    DashboardOverlaysComponent,
  ],
  templateUrl: './app.html',
  styleUrl: './app.css',
})
export class App implements OnInit, OnDestroy {
  readonly state = inject(DashboardStateService);
  readonly authSession = inject(AuthSessionService);
  private router = inject(Router);

  @ViewChild('mobileMenuButton') mobileMenuButton?: ElementRef<HTMLButtonElement>;
  readonly navItems = NAV_ITEMS;
  sidebarCollapsed = signal(false);
  mobileNavOpen = signal(false);
  isDesktopViewport = signal(App.readIsDesktopViewport());
  sidebarHidden = computed(() => !this.isDesktopViewport() && !this.mobileNavOpen());
  currentUrl = signal(this.router.url);
  isOnLiveView = computed(() => this.currentUrl().split(/[?#]/)[0] === '/live-view');
  private routerSub: Subscription | null = null;
  private desktopMediaQuery: MediaQueryList | null = null;
  private readonly onDesktopMediaChange = (event: MediaQueryListEvent) => {
    this.isDesktopViewport.set(event.matches);
    if (event.matches) this.mobileNavOpen.set(false);
  };

  private static readIsDesktopViewport(): boolean {
    if (typeof window === 'undefined') return true;
    if (typeof window.matchMedia === 'function') {
      return window.matchMedia('(min-width: 1024px)').matches;
    }
    return window.innerWidth >= 1024;
  }

  ngOnInit(): void {
    this.isDesktopViewport.set(App.readIsDesktopViewport());
    if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
      this.desktopMediaQuery = window.matchMedia('(min-width: 1024px)');
      this.desktopMediaQuery.addEventListener?.('change', this.onDesktopMediaChange);
    }
    this.currentUrl.set(this.router.url);
    this.routerSub = this.router.events
      .pipe(filter((event): event is NavigationEnd => event instanceof NavigationEnd))
      .subscribe((event) => this.currentUrl.set(event.urlAfterRedirects));
    this.state.init();
  }

  ngOnDestroy(): void {
    this.routerSub?.unsubscribe();
    this.routerSub = null;
    this.desktopMediaQuery?.removeEventListener?.('change', this.onDesktopMediaChange);
    this.desktopMediaQuery = null;
    this.state.destroy();
    this.authSession.destroy();
  }

  @HostListener('window:resize')
  onWindowResize(): void {
    const desktop = App.readIsDesktopViewport();
    this.isDesktopViewport.set(desktop);
    if (desktop) this.mobileNavOpen.set(false);
  }

  toggleSidebar(): void {
    this.sidebarCollapsed.update((v) => !v);
  }

  closeMobileNav(): void {
    this.mobileNavOpen.set(false);
  }

  skipToMainContent(event: Event): void {
    event.preventDefault();
    if (typeof document === 'undefined') return;
    const main = document.getElementById('main-content');
    if (main) {
      main.focus();
      main.scrollIntoView?.({ block: 'start' });
    }
  }

  onImportSelected(event: Event): void {
    const input = event.target as HTMLInputElement;
    const file = input.files?.[0];
    if (file) {
      this.state.importBackupFile(file);
    }
    input.value = '';
  }

  signOut(): void {
    this.authSession.signOut(
      () => this.state.showToast('Signed out of dashboard session.', 'info'),
      (msg) => this.state.showToast(msg, 'error'),
    );
  }

  reauthenticate(): void {
    this.authSession.reauthenticate(this.router.url || '/overview');
  }

  navBadge(id: NavSection): number | null {
    if (id === 'overview') {
      const action = this.state.appCounts().action_required;
      return action > 0 ? action : null;
    }
    if (id === 'console') {
      const errs = (this.state.pipelineStatus()?.logs ?? []).filter(
        (l) => l.level.toUpperCase() === 'ERROR',
      ).length;
      return errs > 0 ? errs : null;
    }
    return null;
  }

  @HostListener('document:keydown', ['$event'])
  onKeydown(event: KeyboardEvent): void {
    if (event.key === 'Escape') {
      if (this.mobileNavOpen()) {
        this.mobileNavOpen.set(false);
        this.mobileMenuButton?.nativeElement.focus();
      } else if (this.state.cancelJobModalId()) this.state.dismissCancelJobModal();
      else if (this.state.selectedApp()) this.state.closeReviewModal();
      else if (this.state.resumeModalOpen()) this.state.resumeModalOpen.set(false);
      else if (this.state.diagModalOpen()) this.state.diagModalOpen.set(false);
      else if (this.state.resolveModalOpen()) this.state.resolveModalOpen.set(false);
      else if (this.state.notificationsDrawerOpen()) this.state.notificationsDrawerOpen.set(false);
      return;
    }

    if (event.altKey && !event.ctrlKey && !event.metaKey) {
      const target = this.navItems.find((item) => item.shortcut === event.key);
      if (target) {
        event.preventDefault();
        void this.router.navigate([target.route]);
      }
    }
  }
}
