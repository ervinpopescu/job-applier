import { CommonModule } from '@angular/common';
import { Component, type OnInit, computed, inject } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { IconComponent } from '../../components/icon.component';
import type { CandidateProfile, SalaryExpectationObject } from '../../models/types';
import { DashboardStateService } from '../../services/dashboard-state.service';

@Component({
  selector: 'app-profile-view',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <div class="space-y-6">
      <!-- Header with Dirty State & Save Actions -->
      <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <div class="flex items-center gap-2.5 flex-wrap">
            <h1 class="text-xl font-semibold tracking-tight text-slate-50">Candidate Profile</h1>
            <span
              *ngIf="state.isProfileDirty()"
              class="px-2 py-0.5 rounded-full text-[11px] font-semibold bg-amber-950/60 border border-amber-600/60 text-amber-300"
            >
              Unsaved changes
            </span>
            <span
              *ngIf="!state.isProfileDirty() && state.profileLastSavedAt()"
              class="px-2 py-0.5 rounded-full text-[11px] font-medium bg-emerald-950/50 border border-emerald-800/70 text-emerald-300"
            >
              Saved at {{ state.profileLastSavedAt() }}
            </span>
          </div>
          <p class="text-xs text-slate-400 mt-1">
            Structured autofill profile and public CV fields preview.
          </p>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            (click)="state.openMainResumeModal()"
            class="px-3 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="file-text" className="w-3.5 h-3.5 text-slate-400"></app-icon>
            <span>Master Resume</span>
          </button>
          <button
            *ngIf="state.isProfileDirty()"
            type="button"
            (click)="state.discardProfileChanges()"
            class="px-3 py-2 rounded-xl bg-slate-900 hover:bg-slate-800 border border-slate-800 text-slate-300 text-xs font-medium transition"
          >
            Discard
          </button>
          <button
            type="button"
            (click)="onSave()"
            [disabled]="state.isSavingProfile() || !canSave()"
            class="px-4 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 disabled:opacity-50 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition"
          >
            <app-icon name="check" className="w-3.5 h-3.5"></app-icon>
            <span>{{ state.isSavingProfile() ? 'Saving...' : 'Save Profile' }}</span>
          </button>
        </div>
      </div>

      <!-- Error State -->
      <div
        *ngIf="state.resourceStates().profile.error && !state.profile()"
        class="rounded-2xl bg-rose-950/30 border border-rose-800/60 p-8 text-center"
      >
        <app-icon name="alert-circle" className="w-9 h-9 text-rose-400 mx-auto mb-2"></app-icon>
        <h2 class="text-sm font-semibold text-rose-200">Unable to load candidate profile</h2>
        <p class="text-xs text-rose-300/80 mt-1">
          {{ state.resourceStates().profile.error?.message }}
        </p>
        <button
          type="button"
          (click)="state.loadProfile()"
          class="mt-4 px-4 py-2 rounded-xl bg-rose-600 hover:bg-rose-500 text-white text-xs font-semibold transition"
        >
          Retry
        </button>
      </div>

      <!-- Editor + Public CV Side Panel -->
      <div *ngIf="state.profile() as p" class="grid grid-cols-1 xl:grid-cols-3 gap-6 items-start">
        <div class="xl:col-span-2 space-y-4">
          <!-- Section 1: Identity & Contact -->
          <section class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
            <div>
              <h2 class="text-sm font-semibold text-slate-100">Identity &amp; Contact</h2>
              <p class="text-[11px] text-slate-400">
                Used only for private application autofill. Never published to the public CV
                allowlist.
              </p>
            </div>

            <div class="grid grid-cols-1 sm:grid-cols-2 gap-4 text-xs">
              <div>
                <label for="profile-name" class="block text-slate-300 font-medium mb-1">
                  Full Name <span class="text-rose-400">*</span>
                </label>
                <input
                  id="profile-name"
                  type="text"
                  [ngModel]="p.full_name"
                  (ngModelChange)="patchField('full_name', $event)"
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                  [ngClass]="
                    nameError() ? 'border-rose-600' : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="nameError()" class="text-[11px] text-rose-400 mt-1">{{ nameError() }}</p>
              </div>

              <div>
                <label for="profile-email" class="block text-slate-300 font-medium mb-1">
                  Email <span class="text-rose-400">*</span>
                </label>
                <input
                  id="profile-email"
                  type="email"
                  [ngModel]="p.email"
                  (ngModelChange)="patchField('email', $event)"
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                  [ngClass]="
                    emailError() ? 'border-rose-600' : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="emailError()" class="text-[11px] text-rose-400 mt-1">
                  {{ emailError() }}
                </p>
              </div>

              <div>
                <label for="profile-phone" class="block text-slate-300 font-medium mb-1"
                  >Phone</label
                >
                <input
                  id="profile-phone"
                  type="text"
                  [ngModel]="p.phone"
                  (ngModelChange)="patchField('phone', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>

              <div class="grid grid-cols-2 gap-3">
                <div>
                  <label for="profile-city" class="block text-slate-300 font-medium mb-1"
                    >City</label
                  >
                  <input
                    id="profile-city"
                    type="text"
                    [ngModel]="p.city"
                    (ngModelChange)="patchField('city', $event)"
                    class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                  />
                </div>
                <div>
                  <label for="profile-country" class="block text-slate-300 font-medium mb-1"
                    >Country</label
                  >
                  <input
                    id="profile-country"
                    type="text"
                    [ngModel]="p.country"
                    (ngModelChange)="patchField('country', $event)"
                    class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                  />
                </div>
              </div>
            </div>
          </section>

          <!-- Section 2: Public Links -->
          <section class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
            <h2 class="text-sm font-semibold text-slate-100">Professional Links</h2>
            <div class="grid grid-cols-1 sm:grid-cols-2 gap-4 text-xs">
              <div>
                <label for="profile-linkedin" class="block text-slate-300 font-medium mb-1"
                  >LinkedIn URL</label
                >
                <input
                  id="profile-linkedin"
                  type="url"
                  [ngModel]="p.linkedin_url"
                  (ngModelChange)="patchField('linkedin_url', $event)"
                  placeholder="https://www.linkedin.com/in/..."
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                  [ngClass]="
                    urlError(p.linkedin_url)
                      ? 'border-rose-600'
                      : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="urlError(p.linkedin_url)" class="text-[11px] text-rose-400 mt-1">
                  {{ urlError(p.linkedin_url) }}
                </p>
              </div>

              <div>
                <label for="profile-github" class="block text-slate-300 font-medium mb-1"
                  >GitHub URL</label
                >
                <input
                  id="profile-github"
                  type="url"
                  [ngModel]="p.github_url"
                  (ngModelChange)="patchField('github_url', $event)"
                  placeholder="https://github.com/..."
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                  [ngClass]="
                    urlError(p.github_url)
                      ? 'border-rose-600'
                      : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="urlError(p.github_url)" class="text-[11px] text-rose-400 mt-1">
                  {{ urlError(p.github_url) }}
                </p>
              </div>

              <div class="sm:col-span-2">
                <label for="profile-portfolio" class="block text-slate-300 font-medium mb-1">
                  Portfolio / Website
                </label>
                <input
                  id="profile-portfolio"
                  type="url"
                  [ngModel]="p.portfolio_url"
                  (ngModelChange)="patchField('portfolio_url', $event)"
                  placeholder="https://example.com"
                  class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                  [ngClass]="
                    urlError(p.portfolio_url)
                      ? 'border-rose-600'
                      : 'border-slate-800 focus:border-emerald-500'
                  "
                />
                <p *ngIf="urlError(p.portfolio_url)" class="text-[11px] text-rose-400 mt-1">
                  {{ urlError(p.portfolio_url) }}
                </p>
              </div>
            </div>
          </section>

          <!-- Section 3: Experience & Compensation -->
          <section class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
            <h2 class="text-sm font-semibold text-slate-100">Career &amp; Screening Defaults</h2>
            <div class="grid grid-cols-1 sm:grid-cols-2 gap-4 text-xs">
              <div>
                <label for="profile-company" class="block text-slate-300 font-medium mb-1"
                  >Current Company</label
                >
                <input
                  id="profile-company"
                  type="text"
                  [ngModel]="p.current_company"
                  (ngModelChange)="patchField('current_company', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>

              <div>
                <label for="profile-title" class="block text-slate-300 font-medium mb-1"
                  >Current Title</label
                >
                <input
                  id="profile-title"
                  type="text"
                  [ngModel]="p.current_title"
                  (ngModelChange)="patchField('current_title', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>

              <div>
                <label for="profile-notice" class="block text-slate-300 font-medium mb-1"
                  >Notice Period</label
                >
                <input
                  id="profile-notice"
                  type="text"
                  [ngModel]="p.notice_period"
                  (ngModelChange)="patchField('notice_period', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>

              <ng-container *ngIf="salaryObject(p) as salary; else legacySalaryField">
                <div
                  class="sm:col-span-2 rounded-xl bg-slate-950/60 border border-slate-800/80 p-3.5 space-y-2.5"
                >
                  <div class="text-slate-300 font-medium">Salary Expectation</div>
                  <div class="grid grid-cols-2 sm:grid-cols-4 gap-3">
                    <div>
                      <label
                        for="profile-salary-minimum"
                        class="block text-[11px] text-slate-400 mb-1"
                      >
                        Minimum
                      </label>
                      <input
                        id="profile-salary-minimum"
                        type="number"
                        [ngModel]="salary.minimum ?? ''"
                        (ngModelChange)="patchSalaryNumber('minimum', $event)"
                        [attr.aria-invalid]="salaryError() ? 'true' : null"
                        [attr.aria-describedby]="salaryError() ? 'profile-salary-error' : null"
                        class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                        [ngClass]="
                          salaryError()
                            ? 'border-rose-600'
                            : 'border-slate-800 focus:border-emerald-500'
                        "
                      />
                    </div>
                    <div>
                      <label
                        for="profile-salary-desired"
                        class="block text-[11px] text-slate-400 mb-1"
                      >
                        Desired
                      </label>
                      <input
                        id="profile-salary-desired"
                        type="number"
                        [ngModel]="salary.desired ?? ''"
                        (ngModelChange)="patchSalaryNumber('desired', $event)"
                        [attr.aria-invalid]="salaryError() ? 'true' : null"
                        [attr.aria-describedby]="salaryError() ? 'profile-salary-error' : null"
                        class="w-full rounded-xl bg-slate-950 border px-3 py-2 text-slate-100 focus:outline-none"
                        [ngClass]="
                          salaryError()
                            ? 'border-rose-600'
                            : 'border-slate-800 focus:border-emerald-500'
                        "
                      />
                    </div>
                    <div>
                      <label
                        for="profile-salary-currency"
                        class="block text-[11px] text-slate-400 mb-1"
                      >
                        Currency
                      </label>
                      <input
                        id="profile-salary-currency"
                        type="text"
                        [ngModel]="salary.currency ?? ''"
                        (ngModelChange)="patchSalaryText('currency', $event)"
                        class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                      />
                    </div>
                    <div>
                      <label
                        for="profile-salary-period"
                        class="block text-[11px] text-slate-400 mb-1"
                      >
                        Period
                      </label>
                      <input
                        id="profile-salary-period"
                        type="text"
                        [ngModel]="salary.period ?? ''"
                        (ngModelChange)="patchSalaryText('period', $event)"
                        class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                      />
                    </div>
                  </div>
                  <p
                    *ngIf="salaryError()"
                    id="profile-salary-error"
                    role="alert"
                    class="text-[11px] text-rose-400"
                  >
                    {{ salaryError() }}
                  </p>
                </div>
              </ng-container>
              <ng-template #legacySalaryField>
                <div>
                  <label for="profile-salary" class="block text-slate-300 font-medium mb-1">
                    Salary Expectation
                  </label>
                  <input
                    id="profile-salary"
                    type="text"
                    [ngModel]="legacySalaryText(p)"
                    (ngModelChange)="patchField('salary_expectation', $event)"
                    class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                  />
                </div>
              </ng-template>

              <div>
                <label for="profile-remote" class="block text-slate-300 font-medium mb-1"
                  >Remote Preference</label
                >
                <input
                  id="profile-remote"
                  type="text"
                  [ngModel]="p.remote_preference"
                  (ngModelChange)="patchField('remote_preference', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>

              <div>
                <label for="profile-sponsorship" class="block text-slate-300 font-medium mb-1">
                  Sponsorship Required
                </label>
                <input
                  id="profile-sponsorship"
                  type="text"
                  [ngModel]="p.sponsorship_required"
                  (ngModelChange)="patchField('sponsorship_required', $event)"
                  class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
                />
              </div>
            </div>
          </section>
        </div>

        <!-- Public CV Allowlist Preview & Privacy Panel -->
        <aside class="rounded-2xl bg-slate-900/90 border border-slate-800 p-5 space-y-4">
          <div class="flex items-start justify-between gap-2">
            <div>
              <h2 class="text-sm font-semibold text-slate-100 flex items-center gap-1.5">
                <app-icon name="shield-check" className="w-4 h-4 text-emerald-400"></app-icon>
                <span>Public CV Preview</span>
              </h2>
              <p class="text-[11px] text-slate-400 mt-0.5">
                Allowlisted public fields from master_resume.json
              </p>
            </div>
            <button
              type="button"
              (click)="state.loadPublicCvPreview()"
              class="text-[11px] text-slate-400 hover:text-slate-100 transition"
            >
              Refresh
            </button>
          </div>

          <div *ngIf="state.isLoadingPublicCv()" class="py-8 text-center text-xs text-slate-400">
            Loading public CV projection...
          </div>

          <ng-container *ngIf="!state.isLoadingPublicCv() && state.publicCvPreview() as pub">
            <div
              *ngIf="pub.status === 'unavailable'"
              class="rounded-xl bg-slate-950/70 border border-dashed border-slate-800 p-4 text-xs text-slate-400 space-y-1.5"
            >
              <div class="font-medium text-slate-200">Public CV not generated yet</div>
              <p class="text-[11px] text-slate-400">
                {{
                  pub.error ||
                    'Add data/master_resume.json to inspect the public CV fields preview.'
                }}
              </p>
            </div>

            <div *ngIf="pub.status === 'ready' && pub.preview as preview" class="space-y-3 text-xs">
              <div class="rounded-xl bg-emerald-950/25 border border-emerald-800/50 p-3 space-y-1">
                <div class="text-[11px] font-semibold text-emerald-300">Public fields preview</div>
                <p class="text-[11px] text-slate-400">
                  Excluded contact fields: {{ excludedContactFields(preview).join(', ') }}
                </p>
              </div>

              <div class="rounded-xl bg-slate-950/80 border border-slate-800 p-3.5 space-y-2">
                <div class="text-sm font-semibold text-slate-100">{{ preview.name }}</div>
                <div *ngIf="preview.location" class="text-[11px] text-slate-400">
                  {{ preview.location }}
                </div>
                <div *ngIf="preview.links.length > 0" class="flex flex-wrap gap-1.5 pt-1">
                  <a
                    *ngFor="let link of preview.links"
                    [href]="link.url"
                    target="_blank"
                    rel="noopener noreferrer"
                    class="px-2 py-0.5 rounded-md bg-slate-900 border border-slate-800 text-[11px] text-sky-300 hover:underline"
                  >
                    {{ link.label }}
                  </a>
                </div>
                <div class="pt-2 border-t border-slate-800/80">
                  <div class="text-[10px] uppercase tracking-wider text-slate-400 mb-1">
                    Published Sections ({{ preview.section_count }})
                  </div>
                  <div class="flex flex-wrap gap-1.5">
                    <span
                      *ngFor="let sec of preview.section_titles"
                      class="px-2 py-0.5 rounded bg-slate-900 text-slate-300 text-[11px]"
                    >
                      {{ sec }}
                    </span>
                  </div>
                </div>
              </div>
            </div>
          </ng-container>
        </aside>
      </div>
    </div>
  `,
})
export class ProfileComponent implements OnInit {
  readonly state = inject(DashboardStateService);

  ngOnInit(): void {
    this.state.loadProfile();
  }

  patchField<K extends keyof CandidateProfile>(key: K, value: CandidateProfile[K]): void {
    this.state.profile.update((prev) => (prev ? { ...prev, [key]: value } : prev));
  }

  salaryObject(p: CandidateProfile): SalaryExpectationObject | null {
    const value = p.salary_expectation;
    if (value && typeof value === 'object' && !Array.isArray(value)) {
      return value;
    }
    return null;
  }

  legacySalaryText(p: CandidateProfile): string {
    return typeof p.salary_expectation === 'string' ? p.salary_expectation : '';
  }

  patchSalaryNumber(field: 'minimum' | 'desired', raw: string | number | null): void {
    this.state.profile.update((prev) => {
      if (!prev) return prev;
      const current = this.salaryObject(prev);
      if (!current) return prev;
      const next: SalaryExpectationObject = { ...current };
      const text = raw === null || raw === undefined ? '' : String(raw).trim();
      if (!text) {
        delete next[field];
      } else {
        const parsed = Number(text);
        if (!Number.isFinite(parsed)) return prev;
        next[field] = parsed;
      }
      return { ...prev, salary_expectation: next };
    });
  }

  patchSalaryText(field: 'currency' | 'period', value: string): void {
    this.state.profile.update((prev) => {
      if (!prev) return prev;
      const current = this.salaryObject(prev);
      if (!current) return prev;
      return { ...prev, salary_expectation: { ...current, [field]: value } };
    });
  }

  nameError = computed(() => {
    const p = this.state.profile();
    if (!p) return null;
    return p.full_name?.trim() ? null : 'Full name is required.';
  });

  emailError = computed(() => {
    const p = this.state.profile();
    if (!p) return null;
    const email = (p.email || '').trim();
    if (!email) return 'Email address is required.';
    return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email) ? null : 'Enter a valid email address.';
  });

  urlError(url: string | undefined): string | null {
    const trimmed = (url || '').trim();
    if (!trimmed) return null;
    return /^https?:\/\/.+/i.test(trimmed) ? null : 'Must start with http:// or https://';
  }

  salaryError = computed(() => {
    const p = this.state.profile();
    if (!p) return null;
    const salary = this.salaryObject(p);
    if (!salary) return null;
    if (
      typeof salary.minimum === 'number' &&
      typeof salary.desired === 'number' &&
      Number.isFinite(salary.minimum) &&
      Number.isFinite(salary.desired) &&
      salary.minimum > salary.desired
    ) {
      return 'Minimum salary cannot exceed desired salary.';
    }
    return null;
  });

  canSave = computed(() => {
    const p = this.state.profile();
    if (!p) return false;
    return (
      !this.nameError() &&
      !this.emailError() &&
      !this.salaryError() &&
      !this.urlError(p.linkedin_url) &&
      !this.urlError(p.github_url) &&
      !this.urlError(p.portfolio_url)
    );
  });

  onSave(): void {
    const p = this.state.profile();
    if (!p || !this.canSave()) return;
    this.state.saveProfile(p);
  }

  excludedContactFields(preview: {
    excluded_contact_fields?: string[];
    stripped_pii_fields: string[];
  }): string[] {
    if (preview.excluded_contact_fields && preview.excluded_contact_fields.length > 0) {
      return preview.excluded_contact_fields;
    }
    if (preview.stripped_pii_fields.length > 0) {
      return preview.stripped_pii_fields;
    }
    return ['email', 'phone', 'address', 'postal_code'];
  }
}
