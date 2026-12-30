import { CommonModule } from '@angular/common';
import { Component, type ElementRef, ViewChild, effect, inject } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { AuthSessionService } from '../services/auth-session.service';
import { DashboardStateService } from '../services/dashboard-state.service';
import { IconComponent } from './icon.component';

@Component({
  selector: 'app-dashboard-overlays',
  standalone: true,
  imports: [CommonModule, FormsModule, IconComponent],
  template: `
    <!-- Toast Notification (always visible even when signed out) -->
    <div
      *ngIf="state.toast().visible"
      role="status"
      aria-live="polite"
      class="fixed bottom-4 left-3 right-3 sm:bottom-6 sm:left-auto sm:right-6 sm:max-w-md z-50 p-3.5 rounded-2xl border shadow-2xl flex items-center gap-2.5 text-xs font-medium backdrop-blur-xl"
      [ngClass]="{
        'bg-emerald-950/95 border-emerald-700/80 text-emerald-100':
          state.toast().type === 'success',
        'bg-rose-950/95 border-rose-700/80 text-rose-100': state.toast().type === 'error',
        'bg-amber-950/95 border-amber-700/80 text-amber-100': state.toast().type === 'warning',
        'bg-slate-900/95 border-slate-700/80 text-slate-100': state.toast().type === 'info',
      }"
    >
      <app-icon
        [name]="
          state.toast().type === 'error'
            ? 'alert-circle'
            : state.toast().type === 'warning'
              ? 'alert-triangle'
              : 'check'
        "
        className="w-4 h-4 shrink-0"
      ></app-icon>
      <span class="break-words">{{ state.toast().message }}</span>
    </div>

    <!-- All private data modals are strictly gated behind the active session -->
    <ng-container *ngIf="!authSession.isSessionBlocked()">
      <!-- Application Review Modal -->
      <div
        *ngIf="state.selectedApp() as detail"
        class="fixed inset-0 z-50 flex items-center justify-center p-0 sm:p-4 bg-slate-950/85 backdrop-blur-sm"
        role="dialog"
        aria-modal="true"
        aria-label="Review application package"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border border-slate-800 w-full max-w-6xl h-[100dvh] sm:h-auto sm:max-h-[92dvh] rounded-none sm:rounded-2xl overflow-hidden shadow-2xl flex flex-col focus:outline-none"
        >
          <div class="p-4 border-b border-slate-800 flex items-start justify-between gap-3">
            <div class="min-w-0">
              <h2 class="text-sm font-semibold text-slate-50 truncate">
                {{ detail.company }} -
                <span class="text-slate-400 font-normal">{{ detail.title }}</span>
              </h2>
              <a
                *ngIf="isValidHttpUrl(detail.job_url); else missingJobUrl"
                [href]="detail.job_url"
                target="_blank"
                rel="noopener noreferrer"
                class="text-xs text-emerald-400 hover:underline inline-flex items-center gap-1 mt-0.5 max-w-full truncate"
              >
                <span class="truncate">{{ detail.job_url }}</span>
                <app-icon name="external-link" className="w-3 h-3 shrink-0"></app-icon>
              </a>
              <ng-template #missingJobUrl>
                <span class="text-xs text-slate-400 inline-block mt-0.5" aria-disabled="true">
                  URL not found
                </span>
              </ng-template>
            </div>
            <div class="flex flex-wrap items-center gap-2 shrink-0">
              <button
                *ngIf="detail.bookmarklet"
                type="button"
                (click)="state.copyText(detail.bookmarklet, 'Autofill bookmarklet')"
                class="px-2.5 py-1.5 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium inline-flex items-center gap-1.5 transition"
              >
                <app-icon name="bookmark" className="w-3.5 h-3.5"></app-icon>
                <span>Copy Bookmarklet</span>
              </button>
              <button
                *ngIf="
                  (detail.status || '').toLowerCase() !== 'applied' && !isFolderOnlyDetail(detail)
                "
                type="button"
                (click)="state.applyForJob(detail.id, 'assisted')"
                class="px-3 py-1.5 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold inline-flex items-center gap-1.5 transition"
              >
                <app-icon name="zap" className="w-3.5 h-3.5"></app-icon>
                <span>Queue</span>
              </button>
              <button
                type="button"
                (click)="state.closeReviewModal()"
                aria-label="Close application review"
                class="p-2 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition"
              >
                <app-icon name="x" className="w-4 h-4"></app-icon>
              </button>
            </div>
          </div>

          <div class="flex-1 grid grid-cols-1 lg:grid-cols-2 gap-4 p-4 overflow-y-auto">
            <!-- PDF Preview -->
            <div
              class="flex flex-col h-[52dvh] lg:h-[520px] rounded-xl border border-slate-800 bg-slate-950 overflow-hidden"
            >
              <div
                class="px-3 py-2.5 bg-slate-900 border-b border-slate-800 flex items-center justify-between gap-2 text-xs"
              >
                <span class="font-medium text-slate-200 truncate">
                  {{ detail.cv_filename || 'Tailored Resume PDF' }}
                </span>
                <div class="flex items-center gap-2 shrink-0">
                  <button
                    type="button"
                    (click)="state.regenerateCv(detail.id)"
                    [disabled]="state.isRegeneratingCv()[detail.id] || isFolderOnlyDetail(detail)"
                    class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition disabled:opacity-50"
                  >
                    {{ state.isRegeneratingCv()[detail.id] ? 'Generating...' : 'Regenerate CV' }}
                  </button>
                  <a
                    *ngIf="detail.cv_pdf_url"
                    [href]="state.api.resolveUrl(detail.cv_pdf_url)"
                    target="_blank"
                    rel="noopener noreferrer"
                    class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition"
                  >
                    Open PDF
                  </a>
                </div>
              </div>
              <iframe
                *ngIf="state.resolveSafeFileUrl(detail.cv_pdf_url) as safePdf"
                [src]="safePdf"
                title="Tailored CV PDF preview"
                class="w-full flex-1 bg-white"
              ></iframe>
              <div
                *ngIf="!detail.cv_pdf_url"
                class="flex-1 flex items-center justify-center p-6 text-xs text-slate-400"
              >
                No PDF artifact found for this application yet.
              </div>
            </div>

            <!-- Cover Letter Editor + Automation History -->
            <div class="flex flex-col gap-4 min-w-0">
              <div
                class="flex flex-col flex-1 rounded-xl border border-slate-800 bg-slate-950 overflow-hidden"
              >
                <div
                  class="px-3 py-2.5 bg-slate-900 border-b border-slate-800 flex items-center justify-between gap-2 text-xs"
                >
                  <span class="font-medium text-slate-200">Cover Letter</span>
                  <div class="flex items-center gap-2">
                    <button
                      type="button"
                      (click)="state.copyText(state.coverLetterDraft(), 'Cover letter')"
                      [disabled]="!state.coverLetterDraft()"
                      class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition disabled:opacity-40"
                    >
                      Copy Letter
                    </button>
                    <button
                      type="button"
                      (click)="state.saveCoverLetter()"
                      [disabled]="state.isSavingCoverLetter() || isFolderOnlyDetail(detail)"
                      class="px-3 py-1 rounded-lg bg-emerald-600 hover:bg-emerald-500 text-white text-xs font-semibold transition disabled:opacity-50"
                    >
                      {{ state.isSavingCoverLetter() ? 'Saving...' : 'Save Letter' }}
                    </button>
                  </div>
                </div>
                <textarea
                  [ngModel]="state.coverLetterDraft()"
                  (ngModelChange)="state.coverLetterDraft.set($event)"
                  [disabled]="isFolderOnlyDetail(detail)"
                  rows="12"
                  aria-label="Cover letter text"
                  class="flex-1 w-full bg-slate-950 p-3.5 text-xs text-slate-200 leading-relaxed focus:outline-none resize-none disabled:opacity-60"
                ></textarea>
              </div>

              <!-- Application Notes -->
              <div class="rounded-xl border border-slate-800 bg-slate-950 overflow-hidden text-xs">
                <div
                  class="px-3 py-2 bg-slate-900 border-b border-slate-800 flex items-center justify-between gap-2"
                >
                  <span class="font-medium text-slate-200">Notes</span>
                  <button
                    type="button"
                    (click)="state.saveNotes()"
                    [disabled]="state.isSavingNotes() || isFolderOnlyDetail(detail)"
                    class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-xs font-medium transition disabled:opacity-50"
                  >
                    {{ state.isSavingNotes() ? 'Saving...' : 'Save Notes' }}
                  </button>
                </div>
                <textarea
                  [ngModel]="state.notesDraft()"
                  (ngModelChange)="state.notesDraft.set($event)"
                  [disabled]="isFolderOnlyDetail(detail)"
                  rows="3"
                  aria-label="Application notes"
                  [placeholder]="
                    isFolderOnlyDetail(detail)
                      ? 'Notes are read-only for folder-only records.'
                      : 'Add notes about this application...'
                  "
                  class="w-full bg-slate-950 p-3 text-xs text-slate-200 leading-relaxed focus:outline-none resize-none disabled:opacity-60"
                ></textarea>
              </div>

              <!-- Per-Application Automation History -->
              <div class="rounded-xl border border-slate-800 bg-slate-950 p-3.5 space-y-2 text-xs">
                <div class="flex items-center justify-between">
                  <span class="font-semibold text-slate-200">Automation History</span>
                  <span class="text-[11px] text-slate-400">
                    {{
                      state.isLoadingAppHistory()
                        ? 'Loading...'
                        : state.appAutomationEvents().length + ' events'
                    }}
                  </span>
                </div>
                <div
                  *ngIf="
                    !state.isLoadingAppHistory() &&
                    state.appAutomationJobs().length === 0 &&
                    state.appAutomationEvents().length === 0
                  "
                  class="text-[11px] text-slate-400"
                >
                  No automation attempts recorded for this application yet.
                </div>
                <div *ngIf="state.appAutomationJobs().length > 0" class="flex flex-wrap gap-1.5">
                  <span
                    *ngFor="let job of state.appAutomationJobs()"
                    class="px-2 py-0.5 rounded bg-slate-900 border border-slate-800 text-[11px] text-slate-300"
                  >
                    {{ job.state || 'queued' }}
                    <span *ngIf="job.outcome_code"> ({{ job.outcome_code }})</span>
                  </span>
                </div>
                <div
                  *ngIf="state.appAutomationEvents().length > 0"
                  class="max-h-36 overflow-y-auto space-y-1 font-mono text-[11px]"
                >
                  <div
                    *ngFor="let ev of state.appAutomationEvents()"
                    class="text-slate-300 border-b border-slate-900 pb-1 break-words"
                  >
                    <span class="text-slate-400">{{ ev.created_at }}</span>
                    [{{ ev.event_type }}] {{ ev.message }}
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>

      <!-- Main Resume Viewer Modal -->
      <div
        *ngIf="state.resumeModalOpen()"
        class="fixed inset-0 z-50 flex items-center justify-center p-0 sm:p-4 bg-slate-950/85 backdrop-blur-sm"
        role="dialog"
        aria-modal="true"
        aria-label="Master resume viewer"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border border-slate-800 w-full max-w-4xl h-[100dvh] sm:h-auto sm:max-h-[90dvh] rounded-none sm:rounded-2xl overflow-hidden shadow-2xl flex flex-col focus:outline-none"
        >
          <div
            class="p-4 border-b border-slate-800 flex flex-wrap items-center justify-between gap-3"
          >
            <div>
              <h2 class="text-sm font-semibold text-slate-50">Master Resume</h2>
              <p class="text-[11px] text-slate-400">
                Canonical source resume used for per-job tailoring
              </p>
            </div>
            <div class="flex flex-wrap items-center gap-2">
              <div
                class="inline-flex rounded-xl bg-slate-950 border border-slate-800 p-0.5 text-xs"
              >
                <button
                  type="button"
                  (click)="state.resumeViewerMode.set('structured')"
                  class="px-2.5 py-1 rounded-lg font-medium transition"
                  [ngClass]="
                    state.resumeViewerMode() === 'structured'
                      ? 'bg-slate-100 text-slate-950'
                      : 'text-slate-400 hover:text-slate-200'
                  "
                >
                  Structured
                </button>
                <button
                  type="button"
                  (click)="state.resumeViewerMode.set('preview')"
                  class="px-2.5 py-1 rounded-lg font-medium transition"
                  [ngClass]="
                    state.resumeViewerMode() === 'preview'
                      ? 'bg-slate-100 text-slate-950'
                      : 'text-slate-400 hover:text-slate-200'
                  "
                >
                  PDF Preview
                </button>
              </div>
              <a
                [href]="state.api.resolveUrl('/api/resume/main.pdf')"
                target="_blank"
                rel="noopener noreferrer"
                class="px-3 py-1.5 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-100 text-xs font-medium inline-flex items-center gap-1.5 transition"
              >
                <app-icon name="download" className="w-3.5 h-3.5"></app-icon>
                <span>Download PDF</span>
              </a>
              <button
                type="button"
                (click)="state.resumeModalOpen.set(false)"
                aria-label="Close master resume"
                class="p-2 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition"
              >
                <app-icon name="x" className="w-4 h-4"></app-icon>
              </button>
            </div>
          </div>

          <div class="p-5 overflow-y-auto space-y-4 text-xs flex-1">
            <div
              *ngIf="state.resumeViewStatus() === 'loading'"
              class="py-10 text-center text-slate-400"
            >
              Loading master resume...
            </div>
            <div
              *ngIf="state.resumeViewStatus() === 'error'"
              class="rounded-xl bg-rose-950/30 border border-rose-800/60 p-4 text-rose-200 space-y-3"
            >
              <p>{{ state.resumeViewError() }}</p>
              <button
                type="button"
                (click)="state.openMainResumeModal()"
                class="px-3 py-1.5 rounded-lg bg-rose-600 hover:bg-rose-500 text-white text-xs font-semibold transition"
              >
                Retry
              </button>
            </div>

            <iframe
              *ngIf="
                state.resumeViewerMode() === 'preview' &&
                state.resolveSafeFileUrl('/api/resume/main.pdf') as mainPdf
              "
              [src]="mainPdf"
              title="Master resume PDF preview"
              class="w-full h-[65dvh] rounded-xl border border-slate-800 bg-white"
            ></iframe>

            <ng-container
              *ngIf="
                state.resumeViewerMode() === 'structured' &&
                state.resumeViewStatus() === 'ready' &&
                state.mainResume() as res
              "
            >
              <div class="rounded-xl bg-slate-950 border border-slate-800 p-4 space-y-2">
                <div class="text-sm font-semibold text-slate-100">
                  {{ res.contact['name'] || 'Candidate Resume' }}
                </div>
                <p class="text-slate-300 leading-relaxed">{{ res.summary }}</p>
              </div>
              <div *ngIf="res.skills.length" class="flex flex-wrap gap-1.5">
                <span
                  *ngFor="let skill of res.skills"
                  class="px-2 py-0.5 rounded-md bg-slate-950 border border-slate-800 text-slate-300 text-[11px]"
                >
                  {{ skill }}
                </span>
              </div>
              <div *ngIf="res.experience.length" class="space-y-3">
                <div
                  *ngFor="let exp of res.experience"
                  class="rounded-xl bg-slate-950 border border-slate-800 p-3.5 space-y-1.5"
                >
                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <span class="font-semibold text-slate-100"
                      >{{ exp.role }} - {{ exp.company }}</span
                    >
                    <span class="text-[11px] font-mono text-slate-400">{{ exp.dates }}</span>
                  </div>
                  <ul class="list-disc pl-4 space-y-1 text-slate-300">
                    <li *ngFor="let d of exp.details">{{ d }}</li>
                  </ul>
                </div>
              </div>
            </ng-container>
          </div>
        </div>
      </div>

      <!-- Diagnostics Modal -->
      <div
        *ngIf="state.diagModalOpen()"
        class="fixed inset-0 z-50 flex items-center justify-center p-3 bg-slate-950/85 backdrop-blur-sm"
        role="dialog"
        aria-modal="true"
        aria-label="Application diagnostics"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border border-slate-800 w-full max-w-3xl max-h-[85dvh] rounded-2xl overflow-hidden shadow-2xl flex flex-col focus:outline-none"
        >
          <div class="p-4 border-b border-slate-800 flex items-center justify-between">
            <h2 class="text-sm font-semibold text-slate-100">Application Diagnostics</h2>
            <button
              type="button"
              (click)="state.diagModalOpen.set(false)"
              aria-label="Close diagnostics"
              class="p-2 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition"
            >
              <app-icon name="x" className="w-4 h-4"></app-icon>
            </button>
          </div>
          <div class="p-4 overflow-y-auto">
            <pre
              class="bg-slate-950 p-4 rounded-xl border border-slate-800 text-[11px] font-mono text-slate-300 overflow-x-auto"
              >{{ state.diagData() | json }}</pre>
          </div>
        </div>
      </div>

      <!-- Resolve Screening Question Modal -->
      <div
        *ngIf="state.resolveModalOpen()"
        class="fixed inset-0 z-50 flex items-center justify-center p-3 bg-slate-950/85 backdrop-blur-sm"
        role="dialog"
        aria-modal="true"
        aria-label="Resolve screening question"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border border-slate-800 w-full max-w-lg rounded-2xl overflow-hidden shadow-2xl focus:outline-none"
        >
          <div class="p-4 border-b border-slate-800 flex items-center justify-between">
            <div>
              <h2 class="text-sm font-semibold text-slate-100">Resolve Screening Question</h2>
              <p class="text-[11px] text-slate-400">Job: {{ state.resolveTargetJobId() }}</p>
            </div>
            <button
              type="button"
              (click)="state.resolveModalOpen.set(false)"
              aria-label="Close resolution modal"
              class="p-2 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition"
            >
              <app-icon name="x" className="w-4 h-4"></app-icon>
            </button>
          </div>
          <div class="p-4 space-y-3 text-xs">
            <div>
              <label for="resolve-question-key" class="block text-slate-300 font-medium mb-1">
                Question Key / Prompt
              </label>
              <input
                id="resolve-question-key"
                type="text"
                [ngModel]="state.resolveQuestionKey()"
                (ngModelChange)="state.resolveQuestionKey.set($event)"
                placeholder="e.g. sponsorship_required or legal_work_auth"
                class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 font-mono text-xs focus:outline-none focus:border-emerald-500"
              />
            </div>

            <div>
              <label for="resolve-answer" class="block text-slate-300 font-medium mb-1">
                Approved Answer (leave empty to continue)
              </label>
              <textarea
                id="resolve-answer"
                rows="3"
                [ngModel]="state.resolveAnswerText()"
                (ngModelChange)="state.resolveAnswerText.set($event)"
                class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
              ></textarea>
            </div>

            <div>
              <div class="flex items-center justify-between mb-1">
                <label for="resolve-scope" class="block text-slate-300 font-medium">
                  Approved Answer Scope
                </label>
                <span
                  class="px-1.5 py-0.5 rounded-md bg-slate-950 border border-slate-800 font-mono text-[10px] text-slate-300"
                >
                  {{ state.resolveScope() }}
                </span>
              </div>
              <select
                id="resolve-scope"
                [ngModel]="state.resolveScope()"
                (ngModelChange)="state.resolveScope.set($event)"
                class="w-full rounded-xl bg-slate-950 border border-slate-800 px-3 py-2 text-slate-100 focus:outline-none focus:border-emerald-500"
              >
                <option value="global">global - reuse across all applications</option>
                <option value="employer">employer - reuse for this employer</option>
                <option value="job">job - single application only</option>
              </select>
            </div>

            <div class="flex justify-end gap-2 pt-2">
              <button
                type="button"
                (click)="state.resolveModalOpen.set(false)"
                class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 font-medium transition"
              >
                Cancel
              </button>
              <button
                type="button"
                (click)="state.submitResolveQuestion()"
                [disabled]="state.isResolvingJob()"
                class="px-4 py-2 rounded-xl bg-emerald-600 hover:bg-emerald-500 text-white font-semibold transition disabled:opacity-50"
              >
                {{ state.isResolvingJob() ? 'Submitting...' : 'Submit Resolution' }}
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- Cancel Queued Job Confirmation Modal -->
      <div
        *ngIf="state.cancelJobModalId() as cancelJobId"
        class="fixed inset-0 z-50 flex items-center justify-center p-3 bg-slate-950/85 backdrop-blur-sm"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="cancel-job-dialog-title"
        aria-describedby="cancel-job-dialog-desc"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border border-slate-800 w-full max-w-md rounded-2xl overflow-hidden shadow-2xl focus:outline-none"
        >
          <div class="p-4 border-b border-slate-800 flex items-center justify-between gap-2">
            <h2 id="cancel-job-dialog-title" class="text-sm font-semibold text-slate-100">
              Cancel Queued Job
            </h2>
            <button
              type="button"
              (click)="state.dismissCancelJobModal()"
              [disabled]="state.isCancellingJob()"
              aria-label="Close cancel job confirmation"
              class="p-1.5 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition disabled:opacity-50"
            >
              <app-icon name="x" className="w-4 h-4"></app-icon>
            </button>
          </div>
          <div class="p-4 space-y-4 text-xs">
            <p id="cancel-job-dialog-desc" class="text-slate-300 leading-relaxed">
              Cancel queued job <span class="font-mono text-slate-100">{{ cancelJobId }}</span
              >? The worker will not execute this queued run.
            </p>
            <div class="flex justify-end gap-2">
              <button
                type="button"
                (click)="state.dismissCancelJobModal()"
                [disabled]="state.isCancellingJob()"
                class="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 text-slate-200 font-medium transition disabled:opacity-50"
              >
                Keep Job
              </button>
              <button
                type="button"
                (click)="state.confirmCancelJob()"
                [disabled]="state.isCancellingJob()"
                class="px-4 py-2 rounded-xl bg-rose-600 hover:bg-rose-500 text-white font-semibold transition disabled:opacity-50"
              >
                {{ state.isCancellingJob() ? 'Cancelling...' : 'Cancel Job' }}
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- Notifications Slide-Over Drawer -->
      <div
        *ngIf="state.notificationsDrawerOpen()"
        class="fixed inset-0 z-50 flex justify-end bg-slate-950/75 backdrop-blur-sm"
        role="dialog"
        aria-modal="true"
        aria-label="Notifications"
        (keydown)="trapFocus($event)"
      >
        <div
          #activeDialog
          tabindex="-1"
          class="bg-slate-900 border-l border-slate-800 w-full max-w-md h-full shadow-2xl flex flex-col focus:outline-none"
        >
          <div class="p-4 border-b border-slate-800 flex items-center justify-between gap-2">
            <div>
              <h2 class="text-sm font-semibold text-slate-100">Alerts &amp; Notifications</h2>
              <p class="text-[11px] text-slate-400">
                {{ state.notifService.unreadCount() }} unread - Stream
                {{ state.notifService.streamConnected() ? 'connected' : 'polling' }}
              </p>
            </div>
            <div class="flex items-center gap-1.5">
              <button
                *ngIf="state.notifService.unreadCount() > 0"
                type="button"
                (click)="state.notifService.ackAll()"
                class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-200 text-[11px] font-medium transition"
              >
                Mark all read
              </button>
              <button
                *ngIf="state.notifService.notifications().length > 0"
                type="button"
                (click)="state.notifService.clearAll()"
                class="px-2.5 py-1 rounded-lg bg-slate-800 hover:bg-rose-950/70 text-slate-300 hover:text-rose-200 text-[11px] font-medium transition"
              >
                Clear all
              </button>
              <button
                type="button"
                (click)="state.notificationsDrawerOpen.set(false)"
                aria-label="Close notifications"
                class="p-2 rounded-xl text-slate-400 hover:text-white hover:bg-slate-800 transition"
              >
                <app-icon name="x" className="w-4 h-4"></app-icon>
              </button>
            </div>
          </div>

          <!-- Notification Preferences -->
          <div class="px-4 py-3 border-b border-slate-800/80 bg-slate-950/50 space-y-2 text-xs">
            <div class="flex items-center justify-between gap-2">
              <label class="inline-flex items-center gap-2 text-slate-300 cursor-pointer">
                <input
                  type="checkbox"
                  [checked]="state.notifService.nativeEnabled()"
                  (change)="
                    state.notifService.setNativeNotificationsEnabled($any($event.target).checked)
                  "
                  class="rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0"
                />
                <span>Browser alerts ({{ state.notifService.permissionState() }})</span>
              </label>
              <label class="inline-flex items-center gap-2 text-slate-300 cursor-pointer">
                <input
                  type="checkbox"
                  [checked]="state.notifService.soundEnabled()"
                  (change)="state.notifService.setSoundEnabled($any($event.target).checked)"
                  class="rounded bg-slate-950 border-slate-700 text-emerald-500 focus:ring-0"
                />
                <span>Sound</span>
              </label>
            </div>
            <button
              type="button"
              (click)="state.notifService.playNotificationSound()"
              class="text-[11px] text-sky-400 hover:underline"
            >
              Test notification sound
            </button>
          </div>

          <div class="flex-1 overflow-y-auto p-4 space-y-2.5 text-xs">
            <div
              *ngIf="state.notifService.notifications().length === 0"
              class="py-12 text-center text-slate-400"
            >
              No alerts recorded yet.
            </div>

            <div
              *ngFor="let n of state.notifService.notifications()"
              class="rounded-xl border p-3 space-y-1"
              [ngClass]="
                n.acknowledged
                  ? 'bg-slate-950/60 border-slate-800/80 text-slate-400'
                  : 'bg-slate-950 border-slate-700 text-slate-100'
              "
            >
              <div class="flex items-start justify-between gap-2">
                <span class="font-semibold">{{ n.title }}</span>
                <button
                  type="button"
                  (click)="state.notifService.dismissNotification(n.notification_id)"
                  aria-label="Dismiss notification"
                  class="text-slate-400 hover:text-slate-200 transition"
                >
                  <app-icon name="x" className="w-3.5 h-3.5"></app-icon>
                </button>
              </div>
              <p class="text-[11px] text-slate-300 leading-relaxed">{{ n.message }}</p>
              <div class="flex items-center justify-between pt-1 text-[10px] text-slate-400">
                <span>{{ n.created_at }}</span>
                <button
                  *ngIf="!n.acknowledged"
                  type="button"
                  (click)="state.notifService.ackNotification(n.notification_id)"
                  class="text-emerald-400 hover:underline font-medium"
                >
                  Acknowledge
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </ng-container>
  `,
})
export class DashboardOverlaysComponent {
  readonly state = inject(DashboardStateService);
  readonly authSession = inject(AuthSessionService);

  private previousFocus: HTMLElement | null = null;
  private activeDialogEl?: HTMLElement;

  @ViewChild('activeDialog')
  set activeDialogRef(ref: ElementRef<HTMLElement> | undefined) {
    if (ref?.nativeElement && ref.nativeElement !== this.activeDialogEl) {
      this.activeDialogEl = ref.nativeElement;
      queueMicrotask(() => ref.nativeElement.focus());
    } else if (!ref) {
      this.activeDialogEl = undefined;
    }
  }

  constructor() {
    effect(() => {
      const anyOpen =
        !this.authSession.isSessionBlocked() &&
        Boolean(
          this.state.selectedApp() ||
          this.state.cancelJobModalId() ||
          this.state.resumeModalOpen() ||
          this.state.diagModalOpen() ||
          this.state.resolveModalOpen() ||
          this.state.notificationsDrawerOpen(),
        );
      if (anyOpen && !this.previousFocus && typeof document !== 'undefined') {
        this.previousFocus = document.activeElement as HTMLElement | null;
      } else if (!anyOpen && this.previousFocus) {
        const el = this.previousFocus;
        this.previousFocus = null;
        queueMicrotask(() => el.focus?.());
      }
    });
  }

  isValidHttpUrl(url: string | null | undefined): boolean {
    const trimmed = (url || '').trim();
    if (!trimmed) return false;
    try {
      const parsed = new URL(trimmed);
      return parsed.protocol === 'http:' || parsed.protocol === 'https:';
    } catch {
      return false;
    }
  }

  isFolderOnlyDetail(detail: { submission_type?: string }): boolean {
    return this.state.isFolderOnly(detail);
  }

  trapFocus(event: KeyboardEvent): void {
    if (event.key !== 'Tab' || !this.activeDialogEl) return;
    const focusables = Array.from(
      this.activeDialogEl.querySelectorAll<HTMLElement>(
        'a[href], button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    );
    if (focusables.length === 0) {
      event.preventDefault();
      this.activeDialogEl.focus();
      return;
    }
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    const active = document.activeElement;
    if (event.shiftKey) {
      if (active === first || active === this.activeDialogEl) {
        event.preventDefault();
        last.focus();
      }
    } else if (active === last) {
      event.preventDefault();
      first.focus();
    }
  }
}
