import type { Routes } from '@angular/router';

export const routes: Routes = [
  { path: '', pathMatch: 'full', redirectTo: 'overview' },
  {
    path: 'overview',
    loadComponent: () =>
      import('./features/overview/overview.component').then((m) => m.OverviewComponent),
    title: 'Overview - Job Applier',
  },
  {
    path: 'scraping',
    loadComponent: () =>
      import('./features/scraping/scraping.component').then((m) => m.ScrapingComponent),
    title: 'Scraping - Job Applier',
  },
  {
    path: 'live-view',
    loadComponent: () =>
      import('./features/live-view/live-view.component').then((m) => m.LiveViewComponent),
    title: 'Live View - Job Applier',
  },
  {
    path: 'console',
    loadComponent: () =>
      import('./features/console/console.component').then((m) => m.ConsoleComponent),
    title: 'Console - Job Applier',
  },
  {
    path: 'metrics',
    loadComponent: () =>
      import('./features/metrics/metrics.component').then((m) => m.MetricsComponent),
    title: 'Metrics - Job Applier',
  },
  {
    path: 'profile',
    loadComponent: () =>
      import('./features/profile/profile.component').then((m) => m.ProfileComponent),
    title: 'Profile - Job Applier',
  },
  {
    path: 'accounts',
    loadComponent: () =>
      import('./features/accounts/accounts.component').then((m) => m.AccountsComponent),
    title: 'Accounts & Auth - Job Applier',
  },
  { path: '**', redirectTo: 'overview' },
];
