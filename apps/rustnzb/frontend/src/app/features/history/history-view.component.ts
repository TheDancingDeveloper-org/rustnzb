import { Component, OnInit, OnDestroy, signal, computed } from '@angular/core';
import { EMPTY, Observable, expand, map, reduce, timeout } from 'rxjs';
import { CommonModule } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { MatDialog } from '@angular/material/dialog';
import { MatSnackBarModule } from '@angular/material/snack-bar';
import { ApiService, POLL_TIMEOUT_MS, pageHidden } from '../../core/services/api.service';
import { HistoryClientRemoval, HistoryEntry, StatusResponse } from '../../core/models/queue.model';
import { ArchivePasswordDialogComponent, ArchivePasswordDialogData } from '../../shared/archive-password-dialog.component';
import { ConfirmService } from '../../shared/confirm.service';
import { IconComponent } from '../../shared/icon.component';
import { httpErrorMessage, showHttpError } from '../../core/http/http-error';
import { AnnouncerService } from '../../core/services/announcer.service';
import { ToastService } from '../../core/services/toast.service';

type StatusFilter = 'all' | 'completed' | 'failed';
type TimeFilter = '7d' | '30d' | 'all';

/** Aggregates the server computes over the whole time window. */
interface HistoryStats {
  completed: number;
  completed_bytes: number;
  failed: number;
  success_pct: number;
  avg_duration_secs: number | null;
  fail_reasons: { reason: string; count: number }[];
}

interface HistoryPage {
  entries: HistoryEntry[];
  /** Entries matching the filters across all pages. */
  total?: number;
  /** All non-trashed history entries regardless of active filters. */
  unfiltered_total?: number;
  categories?: string[];
  stats?: HistoryStats;
}

/** One per-id failure from `POST /api/history/bulk`. */
interface BulkFailure {
  id: string;
  error?: { status?: number; error_kind?: string; human_readable?: string };
}

/** One entry moved into the undo window by a trashed delete. */
interface TrashedEntry {
  id: string;
  name?: string;
  status?: string;
}

interface TrashResult {
  status: boolean;
  entries: TrashedEntry[];
  purge_after: string;
}

interface BulkResult {
  status: boolean;
  succeeded: number;
  failed: number;
  failures?: BulkFailure[];
  trashed?: TrashResult;
}

interface RestoreResult {
  status: boolean;
  restored: string[];
  failures?: BulkFailure[];
}

const PAGE_SIZE = 50;

/**
 * Keep the Undo action on screen no longer than the server will honour it.
 * A missing or unparseable deadline falls back to the toast's own window.
 */
export function undoDuration(purgeAfter: string | undefined, now = Date.now()): number | undefined {
  if (!purgeAfter) return undefined;
  const deadline = Date.parse(purgeAfter);
  if (Number.isNaN(deadline)) return undefined;
  return Math.max(1_000, deadline - now);
}
const EXPORT_PAGE_SIZE = 200;
/** Window for the stat cards when the list has no time filter. */
const DEFAULT_STATS_DAYS = 7;

@Component({
  selector: 'app-history-view',
  standalone: true,
  imports: [CommonModule, FormsModule, MatSnackBarModule, IconComponent],
  template: `
    <!-- Stat cards -->
    <div class="cards4">
      <div class="card">
        <div class="label">Completed · {{ statCards().windowLabel }}</div>
        <div class="val">{{ statCards().completed }}</div>
        <div class="sub">{{ formatBytes(statCards().completedBytes) }}</div>
      </div>
      <div class="card">
        <div class="label">Failed · {{ statCards().windowLabel }}</div>
        <div class="val">{{ statCards().failed }}</div>
        <div class="sub">{{ statCards().failReasons }}</div>
      </div>
      <div class="card">
        <div class="label">Success rate</div>
        <div class="val">{{ statCards().successPct }}%</div>
        <div class="bar green"><div [style.width.%]="statCards().successPct"></div></div>
        <div class="sub">Of recent jobs</div>
      </div>
      <div class="card">
        <div class="label">Avg job duration</div>
        <div class="val">{{ statCards().avgDurationLabel }}</div>
        <div class="sub">Download + post-processing</div>
      </div>
    </div>

    <!-- History panel -->
    <div class="panel">
      <h3>History
        <span class="hint">{{ rangeLabel() }}</span>
      </h3>
      <div class="body">
        <div class="search-bar">
          <input
            placeholder="Filter name…"
            aria-label="Filter history by name"
            [(ngModel)]="nameFilter"
            (ngModelChange)="onNameFilterChanged()"
          />
          <select aria-label="Filter history by status" [(ngModel)]="filterStatus" (ngModelChange)="onFiltersChanged()">
            <option value="all">All statuses</option>
            <option value="completed">Completed</option>
            <option value="failed">Failed</option>
          </select>
          <select aria-label="Filter history by category" [(ngModel)]="filterCategory" (ngModelChange)="onFiltersChanged()">
            <option value="">All categories</option>
            @for (cat of categoryOptions(); track cat) { <option [value]="cat">{{ cat }}</option> }
          </select>
          <select aria-label="Filter history by time range" [(ngModel)]="filterTime" (ngModelChange)="onFiltersChanged()">
            <option value="all">All time</option>
            <option value="7d">Last 7 days</option>
            <option value="30d">Last 30 days</option>
          </select>
          @if (hasActiveFilters()) {
            <button class="btn ghost" (click)="resetFilters()" title="Show all history">Reset filters</button>
          }
          <button class="btn ghost" (click)="exportCsv()" [disabled]="exporting()" title="Exports every entry matching the filters">
            {{ exporting() ? 'Exporting…' : 'Export CSV' }}
          </button>
          @if (failedCount() > 0) {
            <button class="btn ghost" (click)="clearByStatus('failed')" [disabled]="clearingStatus() !== null">
              {{ clearingStatus() === 'failed' ? 'Clearing…' : 'Clear failed' }}
            </button>
          }
          @if (completedCount() > 0) {
            <button class="btn ghost" (click)="clearByStatus('completed')" [disabled]="clearingStatus() !== null">
              {{ clearingStatus() === 'completed' ? 'Clearing…' : 'Clear completed' }}
            </button>
          }
          @if (unfilteredTotal() > 0) {
            <button class="btn danger" (click)="clearAll()">Clear all</button>
          }
        </div>
        @if (selectedIds().size > 0) {
          <div class="bulk-bar" role="group" aria-label="Bulk actions">
            <span class="bulk-count" aria-live="polite">{{ selectedIds().size }} selected</span>
            <button class="btn sm" (click)="bulkRetry()" [disabled]="bulkBusy()">
              <app-icon name="retry" [size]="11" /> Retry
            </button>
            <button class="btn sm danger" (click)="bulkDelete()" [disabled]="bulkBusy()">Delete</button>
            <button class="btn sm ghost" (click)="clearSelection()" aria-label="Clear selection">
              <app-icon name="close" [size]="11" />
            </button>
          </div>
        }
      </div>
      <div class="body flush">
        <table class="data">
          <thead>
            <tr>
              <th class="select-column">
                <input
                  type="checkbox"
                  aria-label="Select all entries on this page"
                  [checked]="allPageSelected()"
                  [disabled]="filteredEntries().length === 0"
                  (change)="toggleSelectAll($event)"
                />
              </th>
              <th class="name-column">Name</th>
              <th>Category</th>
              <th>Size</th>
              <th>Avg speed</th>
              <th>Duration</th>
              <th>Completed</th>
              <th>Status</th>
              <th style="width:1%"></th>
            </tr>
          </thead>
          <tbody>
            @for (e of filteredEntries(); track e.id) {
              <tr
                class="history-row"
                [class.selected]="selectedId() === e.id"
                [class.checked]="selectedIds().has(e.id)"
                tabindex="0"
                [attr.aria-expanded]="selectedId() === e.id"
                (click)="selectEntry(e)"
                (keydown.enter)="selectEntry(e)"
                (keydown.space)="$event.preventDefault(); selectEntry(e)"
              >
                <td class="select-cell" (click)="$event.stopPropagation()">
                  <input
                    type="checkbox"
                    [checked]="selectedIds().has(e.id)"
                    [attr.aria-label]="'Select ' + e.name"
                    (change)="toggleSelected(e.id)"
                    (keydown.enter)="$event.stopPropagation()"
                    (keydown.space)="$event.stopPropagation()"
                  />
                </td>
                <td class="name-cell">
                  <div class="e-name" [class.dim]="e.status === 'failed'" [title]="e.name">{{ e.name }}</div>
                  @if (e.error_message) {
                    <div class="e-err" [title]="e.error_message">{{ e.error_message }}</div>
                  }
                  @if (e.client_removal; as removal) {
                    <div class="e-removed" [title]="clientRemovalText(removal)">
                      <span class="tag removed">{{ removal.files_deleted ? 'Files removed' : 'Removed' }}</span>
                      {{ clientRemovalText(removal) }}
                    </div>
                  }
                </td>
                <td>
                  @if (e.category) { <span class="tag cat">{{ e.category }}</span> }
                </td>
                <td>{{ formatBytes(e.total_bytes) }}</td>
                <td>{{ formatSpeed(averageSpeed(e)) }}</td>
                <td>{{ formatDuration(e.added_at, e.completed_at) }}</td>
                <td>{{ relativeTime(e.completed_at) }}</td>
                <td>
                  <span class="status-pill" [class]="e.status === 'completed' ? 's-ok' : 's-fail'">
                    {{ e.status }}
                  </span>
                </td>
                <td class="actions-cell">
                  <div class="actions">
                    @if (e.status === 'failed') {
                      <button class="row-action warn" (click)="$event.stopPropagation(); retry(e.id)">
                        <app-icon name="retry" [size]="11" /> retry
                      </button>
                      <button class="row-action warn" (click)="$event.stopPropagation(); retryWithPassword(e)">
                        <app-icon name="retry" [size]="11" /> retry with password
                      </button>
                    }
                    @if (e.status === 'completed' && webdavEnabled()) {
                      <button class="row-action media" (click)="$event.stopPropagation(); addToMedia(e.id)" title="Add to Media Library">
                        <app-icon name="play" [size]="11" /> media
                      </button>
                    }
                    <button class="row-action" (click)="$event.stopPropagation(); openOutput(e)">open</button>
                    <button class="row-action danger" (click)="$event.stopPropagation(); remove(e.id)" aria-label="Delete">
                      <app-icon name="close" [size]="11" />
                    </button>
                  </div>
                </td>
              </tr>
              @if (selectedId() === e.id) {
                @let detail = selectedEntry() || e;
                <tr class="detail-row">
                  <td colspan="9">
                    @if (detailLoading()) {
                      <div class="detail-loading">Loading download details…</div>
                    } @else {
                      <div class="detail-panel">
                        <div class="detail-head">
                          <div>
                            <div class="detail-title">{{ detail.name }}</div>
                            <div class="detail-path">{{ detail.output_dir || 'No output path recorded' }}</div>
                          </div>
                          <button class="row-action" (click)="closeDetails()" aria-label="Close details">close</button>
                        </div>
                        <div class="detail-metrics">
                          <div><span>Downloaded</span><b>{{ formatBytes(detail.downloaded_bytes) }} / {{ formatBytes(detail.total_bytes) }}</b></div>
                          <div><span>Average speed</span><b>{{ formatSpeed(averageSpeed(detail)) }}</b></div>
                          <div><span>Total duration</span><b>{{ formatDuration(detail.added_at, detail.completed_at) }}</b></div>
                          <div><span>Articles served</span><b>{{ articleServed(detail) }}</b></div>
                          <div><span>Articles missing</span><b>{{ articleMissing(detail) }}</b></div>
                          <div><span>Availability</span><b>{{ availability(detail) }}</b></div>
                        </div>

                        @if (detail.server_stats.length > 0) {
                          <h4>News server usage</h4>
                          <table class="detail-table">
                            <thead><tr><th>Server</th><th>Hits</th><th>Served</th><th>Missing</th><th>Downloaded</th></tr></thead>
                            <tbody>
                              @for (server of detail.server_stats; track server.server_id) {
                                <tr>
                                  <td>{{ server.server_name || server.server_id }}</td>
                                  <td>{{ server.articles_downloaded + server.articles_failed }}</td>
                                  <td>{{ server.articles_downloaded }}</td>
                                  <td>{{ server.articles_failed }}</td>
                                  <td>{{ formatBytes(server.bytes_downloaded) }}</td>
                                </tr>
                              }
                            </tbody>
                          </table>
                        }

                        @if (detail.stages.length > 0) {
                          <h4>Processing stages</h4>
                          <div class="stages">
                            @for (stage of detail.stages; track stage.name) {
                              <div class="stage">
                                <span class="status-pill" [class]="stage.status === 'success' ? 's-ok' : stage.status === 'failed' ? 's-fail' : 's-paused'">{{ stage.status }}</span>
                                <b>{{ stage.name }}</b>
                                <span>{{ formatStageDuration(stage.duration_secs) }}</span>
                                @if (stage.message) { <span class="stage-message">{{ stage.message }}</span> }
                              </div>
                            }
                          </div>
                        }
                        @if (detail.error_message) {
                          <div class="detail-error">{{ detail.error_message }}</div>
                        }
                      </div>
                    }
                  </td>
                </tr>
              }
            }

            @if (loading()) {
              <tr>
                <td colspan="9" class="empty-cell">Loading…</td>
              </tr>
            } @else if (loadError()) {
              <tr>
                <td colspan="9" class="empty-cell error-cell" role="alert">
                  {{ loadError() }}
                  <button class="row-action" (click)="load()">Retry</button>
                </td>
              </tr>
            } @else if (filteredEntries().length === 0) {
              <tr>
                <td colspan="9" class="empty-cell">
                  @if (narrowingFilters()) {
                    No entries match the current filter.
                  } @else if (filterTime === 'all') {
                    No download history yet. Finished jobs will show up here.
                  } @else {
                    No downloads finished in the last {{ filterTime === '7d' ? '7 days' : '30 days' }}.
                  }
                </td>
              </tr>
            }
          </tbody>
        </table>
      </div>
      @if (hasPrev() || hasNext()) {
        <div class="pager">
          <button class="btn ghost" (click)="prevPage()" [disabled]="!hasPrev()">‹ Newer</button>
          <span class="hint">{{ rangeLabel() }}</span>
          <button class="btn ghost" (click)="nextPage()" [disabled]="!hasNext()">Older ›</button>
        </div>
      }
    </div>
  `,
  styles: [`
    :host { display: block; }
    .name-column, .name-cell { width: 36%; }
    .name-cell { max-width: 0; }
    .e-name, .e-err {
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }
    .e-name { color: var(--text); font-size: 13px; }
    .e-name.dim { color: var(--mute); }
    .e-err { color: var(--danger); font-size: 11px; margin-top: 2px; opacity: .8; }
    .e-removed {
      color: var(--mute); font-size: 11px; margin-top: 2px;
      overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    }
    .tag.removed { font-size: 10px; margin-right: 4px; }
    .empty-cell {
      text-align: center; padding: 36px 20px !important;
      color: var(--mute); font-size: 13px;
    }
    .error-cell { color: var(--danger); }
    .error-cell .row-action { margin-left: 10px; }
    .row-action.media { color: var(--accent, #7c6af7); border-color: var(--accent, #7c6af7); }
    .actions-cell {
      white-space: nowrap;
    }
    .actions {
      display: flex;
      align-items: center;
      justify-content: flex-end;
      gap: 2px;
    }
    .pager {
      display: flex; align-items: center; justify-content: flex-end; gap: 10px;
      padding: 10px 14px; border-top: 1px solid var(--line);
    }
    .select-column, .select-cell { width: 34px; padding-right: 0 !important; }
    .select-cell input, .select-column input { cursor: pointer; }
    .history-row.checked td { background: var(--row-hover); }
    .bulk-bar {
      display: flex; align-items: center; gap: 8px;
      margin: -4px 0 12px; padding: 8px 10px;
      background: var(--panel2); border: 1px solid var(--line); border-radius: 6px;
    }
    .bulk-count { color: var(--mute); font-size: 12px; margin-right: 4px; }
    .history-row { cursor: pointer; }
    .history-row:focus { outline: 1px solid var(--accent); outline-offset: -1px; }
    .history-row.selected td { background: var(--row-hover); border-bottom-color: transparent; }
    .detail-row > td { padding: 0 !important; background: var(--panel2); }
    .detail-loading { padding: 22px; color: var(--mute); }
    .detail-panel { padding: 16px 18px 18px; border-bottom: 1px solid var(--line); }
    .detail-head { display: flex; justify-content: space-between; gap: 16px; margin-bottom: 14px; }
    .detail-title { font-weight: 600; font-size: 14px; }
    .detail-path { color: var(--mute); font-size: 11px; margin-top: 3px; word-break: break-all; }
    .detail-metrics { display: grid; grid-template-columns: repeat(6, minmax(0, 1fr)); gap: 8px; }
    .detail-metrics > div { padding: 9px; background: var(--panel); border: 1px solid var(--line); border-radius: 5px; }
    .detail-metrics span { display: block; color: var(--mute); font-size: 10px; text-transform: uppercase; letter-spacing: .3px; }
    .detail-metrics b { display: block; margin-top: 3px; font-size: 12px; }
    h4 { margin: 16px 0 7px; color: var(--mute); font-size: 11px; text-transform: uppercase; letter-spacing: .4px; }
    .detail-table { width: 100%; border-collapse: collapse; font-size: 12px; }
    .detail-table th, .detail-table td { padding: 6px 8px; border: 1px solid var(--line); text-align: left; }
    .detail-table th { color: var(--mute); font-weight: 500; }
    .stages { display: flex; flex-direction: column; gap: 5px; }
    .stage { display: grid; grid-template-columns: 72px 150px 70px 1fr; gap: 8px; align-items: center; font-size: 12px; }
    .stage > span:not(.status-pill) { color: var(--mute); }
    .stage-message { overflow-wrap: anywhere; }
    .detail-error { margin-top: 14px; padding: 9px 11px; color: var(--danger); background: var(--fail-bg); border-radius: 5px; font-size: 12px; }
    @media (max-width: 1000px) {
      .detail-metrics { grid-template-columns: repeat(3, minmax(0, 1fr)); }
    }
  `],
})
export class HistoryViewComponent implements OnInit, OnDestroy {
  loading = signal(true);
  /** Set when the last history fetch failed; the table shows it with a Retry. */
  loadError = signal<string | null>(null);
  /** The current page of entries, already filtered by the server. */
  entries = signal<HistoryEntry[]>([]);
  /** Entries matching the filters across all pages. */
  total = signal(0);
  /** All non-trashed history entries regardless of active filters. */
  unfilteredTotal = signal(0);
  offset = signal(0);
  readonly pageSize = PAGE_SIZE;
  exporting = signal(false);
  private categories = signal<string[] | null>(null);
  stats = signal<HistoryStats | null>(null);
  private loadSeq = 0;
  private nameDebounce: ReturnType<typeof setTimeout> | null = null;
  selectedId = signal<string | null>(null);
  selectedEntry = signal<HistoryEntry | null>(null);
  /** Ids ticked for a bulk action on the current page. */
  selectedIds = signal<Set<string>>(new Set());
  /** Set while a bulk request is in flight, so a double click cannot repeat it. */
  bulkBusy = signal(false);
  /** Status-wide clear in progress: `completed`, `failed` or null. */
  clearingStatus = signal<'completed' | 'failed' | null>(null);
  detailLoading = signal(false);
  webdavEnabled = signal(false);
  filterStatus: StatusFilter = 'all';
  filterCategory = '';
  /** The list shows all history by default; the stat cards still use a 7-day window. */
  filterTime: TimeFilter = 'all';
  nameFilter = '';

  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private loadInFlight = false;

  constructor(
    private api: ApiService,
    private toast: ToastService,
    private confirmSvc: ConfirmService,
    private announcer: AnnouncerService,
    private dialog: MatDialog,
  ) {}

  ngOnInit(): void {
    this.load();
    this.api.get<StatusResponse>('/status').subscribe({
      next: s => this.webdavEnabled.set(!!s.webdav_enabled),
      error: err => showHttpError(this.toast, err, 'Failed to load WebDAV status'),
    });
    this.pollTimer = setInterval(() => this.poll(), 5000);
  }

  /** Background refresh: skipped while the tab is hidden or a load is still running. */
  poll(): void {
    if (pageHidden() || this.loadInFlight) return;
    this.load();
  }

  ngOnDestroy(): void {
    if (this.pollTimer) clearInterval(this.pollTimer);
    if (this.nameDebounce) clearTimeout(this.nameDebounce);
  }

  /** Query parameters for the active filters (shared by paging and export). */
  private filterParams(): Record<string, string> {
    const params: Record<string, string> = {};
    if (this.filterStatus !== 'all') params['status'] = this.filterStatus;
    if (this.filterCategory) params['category'] = this.filterCategory;
    const name = this.nameFilter.trim();
    if (name) params['search'] = name;
    if (this.filterTime !== 'all') params['days'] = this.filterTime === '7d' ? '7' : '30';
    return params;
  }

  load(): void {
    const seq = ++this.loadSeq;
    this.loadInFlight = true;
    const params = { offset: String(this.offset()), limit: String(PAGE_SIZE), ...this.filterParams() };
    this.api.get<HistoryPage>('/history', params).pipe(timeout(POLL_TIMEOUT_MS)).subscribe({
      next: r => {
        // A slower response for superseded filters/page must not win.
        if (seq !== this.loadSeq) return;
        this.loadInFlight = false;
        const entries = r.entries || [];
        const total = r.total ?? entries.length;
        // The page we were on vanished (deletes, retention): go to the last one.
        if (entries.length === 0 && this.offset() > 0 && this.offset() >= total) {
          this.offset.set(Math.max(0, Math.ceil(total / PAGE_SIZE) - 1) * PAGE_SIZE);
          this.load();
          return;
        }
        this.entries.set(entries);
        this.pruneSelection(entries);
        this.total.set(total);
        this.unfilteredTotal.set(r.unfiltered_total ?? total);
        this.categories.set(r.categories ?? null);
        if (this.filterTime === 'all') this.loadDefaultStats(seq);
        else this.stats.set(r.stats ?? null);
        this.loadError.set(null);
        this.loading.set(false);
      },
      error: err => {
        if (seq !== this.loadSeq) return;
        this.loadInFlight = false;
        this.loadError.set(httpErrorMessage(err, "Couldn't load download history"));
        this.loading.set(false);
      },
    });
  }

  /**
   * With no time filter the list is all-time, but the stat cards keep their
   * 7-day window: fetch it with a one-row request.
   */
  private loadDefaultStats(seq: number): void {
    const params = { offset: '0', limit: '1', days: String(DEFAULT_STATS_DAYS) };
    this.api.get<HistoryPage>('/history', params).pipe(timeout(POLL_TIMEOUT_MS)).subscribe({
      next: r => {
        if (seq === this.loadSeq) this.stats.set(r.stats ?? null);
      },
      error: () => {
        // The cards keep their last values; the list itself loaded fine.
      },
    });
  }

  /** Any filter, the time window included, is narrowing the list. */
  hasActiveFilters(): boolean {
    return this.narrowingFilters() || this.filterTime !== 'all';
  }

  resetFilters(): void {
    if (this.nameDebounce) clearTimeout(this.nameDebounce);
    this.filterStatus = 'all';
    this.filterCategory = '';
    this.filterTime = 'all';
    this.nameFilter = '';
    this.onFiltersChanged();
  }

  onFiltersChanged(): void {
    this.offset.set(0);
    this.closeDetails();
    this.clearSelection();
    this.load();
  }

  onNameFilterChanged(): void {
    if (this.nameDebounce) clearTimeout(this.nameDebounce);
    this.nameDebounce = setTimeout(() => this.onFiltersChanged(), 250);
  }

  hasPrev(): boolean {
    return this.offset() > 0;
  }

  hasNext(): boolean {
    return this.offset() + PAGE_SIZE < this.total();
  }

  prevPage(): void {
    if (!this.hasPrev()) return;
    this.offset.set(Math.max(0, this.offset() - PAGE_SIZE));
    this.load();
  }

  nextPage(): void {
    if (!this.hasNext()) return;
    this.offset.set(this.offset() + PAGE_SIZE);
    this.load();
  }

  rangeLabel(): string {
    const total = this.total();
    if (total === 0) return '0 of 0';
    const start = Math.min(this.offset() + 1, total);
    const end = Math.min(this.offset() + PAGE_SIZE, total);
    return `${start}–${end} of ${total}`;
  }

  /** Filters other than the time window are narrowing the list. */
  narrowingFilters(): boolean {
    return this.filterStatus !== 'all' || !!this.filterCategory || !!this.nameFilter.trim();
  }

  selectEntry(entry: HistoryEntry): void {
    if (this.selectedId() === entry.id) {
      this.closeDetails();
      return;
    }
    this.selectedId.set(entry.id);
    this.selectedEntry.set(entry);
    this.detailLoading.set(true);
    this.api.get<HistoryEntry>(`/history/${encodeURIComponent(entry.id)}`).subscribe({
      next: detail => {
        this.selectedEntry.set(detail);
        this.detailLoading.set(false);
      },
      error: err => {
        this.detailLoading.set(false);
        showHttpError(this.toast, err, 'Failed to load download details');
      },
    });
  }

  closeDetails(): void {
    this.selectedId.set(null);
    this.selectedEntry.set(null);
    this.detailLoading.set(false);
  }

  /** All categories in history (server-provided), not just the visible page. */
  categoryOptions = computed(
    () =>
      this.categories() ??
      Array.from(new Set(this.entries().map(e => e.category).filter(c => !!c))).sort(),
  );

  /** The current page; filtering happens server-side. */
  filteredEntries(): HistoryEntry[] {
    return this.entries();
  }

  /**
   * The 4 stat cards at the top. The server computes them over the whole
   * time window (ignoring the status/category/name filters) so the
   * success-rate card stays meaningful when the user filters to failures.
   */
  statCards = computed(() => {
    const st = this.stats();
    const failed = st?.failed ?? 0;
    const topReasons = (st?.fail_reasons ?? [])
      .slice(0, 2)
      .map(r => `${r.count} ${r.reason}`)
      .join(' · ');
    return {
      windowLabel: this.filterTime === '30d' ? '30 days' : '7 days',
      completed: st?.completed ?? 0,
      completedBytes: st?.completed_bytes ?? 0,
      failed,
      failReasons: failed === 0 || !topReasons ? 'none' : topReasons,
      successPct: st?.success_pct ?? 0,
      avgDurationLabel:
        st?.avg_duration_secs != null ? this.formatShortDuration(st.avg_duration_secs) : '—',
    };
  });

  // ---- Selection ----

  /** The page's entries are the selection scope; filters change it. */
  allPageSelected(): boolean {
    const entries = this.filteredEntries();
    return entries.length > 0 && entries.every((e) => this.selectedIds().has(e.id));
  }

  toggleSelected(id: string): void {
    const next = new Set(this.selectedIds());
    if (next.has(id)) next.delete(id);
    else next.add(id);
    this.selectedIds.set(next);
    this.announceSelection();
  }

  toggleSelectAll(ev: Event): void {
    if ((ev.target as HTMLInputElement).checked) {
      this.selectedIds.set(new Set(this.filteredEntries().map((e) => e.id)));
    } else {
      this.selectedIds.set(new Set());
    }
    this.announceSelection();
  }

  clearSelection(): void {
    this.selectedIds.set(new Set());
    this.announceSelection();
  }

  /** Spoken count; the visible chip is also a live region with the same text. */
  private announceSelection(): void {
    const count = this.selectedIds().size;
    this.announcer.announce(count === 0 ? 'Selection cleared' : `${count} selected`);
  }

  /**
   * Drop ids that are no longer on the page after a reload (deletion,
   * retention, a filter change), so an action cannot name a row the user
   * can no longer see.
   */
  private pruneSelection(entries: HistoryEntry[]): void {
    const visible = new Set(entries.map((e) => e.id));
    const cur = this.selectedIds();
    const next = new Set([...cur].filter((id) => visible.has(id)));
    if (next.size !== cur.size) this.selectedIds.set(next);
  }

  completedCount(): number {
    return this.stats()?.completed ?? 0;
  }

  failedCount(): number {
    return this.stats()?.failed ?? 0;
  }

  // ---- Bulk actions ----

  /** POST /api/history/bulk; one request, per-id failures in the response. */
  private runBulk(body: Record<string, unknown>, verb: string, count: number): void {
    this.bulkBusy.set(true);
    this.api.post<BulkResult>('/history/bulk', body).subscribe({
      next: (result) => {
        this.bulkBusy.set(false);
        this.clearSelection();
        const failed = result?.failed ?? 0;
        if (failed > 0) {
          const message = `Failed to ${verb} ${failed} of ${count} entr${count === 1 ? 'y' : 'ies'}`;
          showHttpError(this.toast, this.bulkFailure(result), message);
          this.announcer.announceError(httpErrorMessage(this.bulkFailure(result), message));
        } else {
          const done = this.bulkPast(verb, result?.succeeded ?? count);
          const trashed = result?.trashed?.entries?.map((e) => e.id) ?? [];
          if (trashed.length > 0) {
            this.offerUndo(done, trashed, result?.trashed?.purge_after);
          } else {
            this.toast.success(done);
            this.announcer.announce(done);
          }
        }
        this.load();
      },
      error: (err) => {
        this.bulkBusy.set(false);
        showHttpError(this.toast, err, `Failed to ${verb} history entries`);
      },
    });
  }

  /** The first per-id failure shaped like an HTTP error, for the toast. */
  private bulkFailure(result: BulkResult | null): unknown {
    const first = result?.failures?.[0];
    if (!first) return null;
    return {
      status: first.error?.status ?? 500,
      error: {
        human_readable: first.error?.human_readable,
        error_kind: first.error?.error_kind,
      },
    };
  }

  private bulkPast(verb: string, count: number): string {
    const noun = count === 1 ? 'entry' : 'entries';
    return verb === 'delete' ? `Deleted ${count} ${noun}` : `Retrying ${count} ${noun}`;
  }

  bulkRetry(): void {
    const ids = Array.from(this.selectedIds());
    if (ids.length === 0 || this.bulkBusy()) return;
    this.runBulk({ action: 'retry', ids }, 'retry', ids.length);
  }

  bulkDelete(): void {
    const ids = Array.from(this.selectedIds());
    if (ids.length === 0 || this.bulkBusy()) return;
    // Undo is the confirmation: the rows are hidden, not destroyed, until the
    // window closes, so an accidental click costs one click to reverse.
    this.runBulk({ action: 'delete', ids, trash: true }, 'delete', ids.length);
  }

  /**
   * "Clear failed/completed": every entry of that status matching the
   * current filters (not just the page). The action is undoable, but it spans
   * rows the user cannot see, so it still asks first.
   */
  clearByStatus(status: 'completed' | 'failed'): void {
    if (this.clearingStatus() !== null) return;
    const count = status === 'failed' ? this.failedCount() : this.completedCount();
    this.confirmSvc
      .confirm({
        title: `Clear ${count} ${status} entr${count === 1 ? 'y' : 'ies'}?`,
        message: `Every ${status} entry in the current time range${
          this.narrowingFilters() ? ' and filter' : ''
        } is removed. Downloaded files are kept; you can undo this for a few seconds.`,
        confirmLabel: `Clear ${status}`,
        danger: true,
      })
      .subscribe((ok) => {
        if (!ok) return;
        this.clearingStatus.set(status);
        const body: Record<string, unknown> = {
          action: 'delete',
          status,
          ids: [],
          trash: true,
        };
        if (this.filterTime !== 'all') body['days'] = this.filterTime === '7d' ? 7 : 30;
        if (this.filterCategory) body['category'] = this.filterCategory;
        const search = this.nameFilter.trim();
        if (search) body['search'] = search;
        this.api.post<BulkResult>('/history/bulk', body).subscribe({
          next: (result) => {
            this.clearingStatus.set(null);
            const removed = result?.succeeded ?? 0;
            const done = `Cleared ${removed} ${status} entr${removed === 1 ? 'y' : 'ies'}`;
            const trashed = result?.trashed?.entries?.map((e) => e.id) ?? [];
            if (trashed.length > 0) this.offerUndo(done, trashed, result?.trashed?.purge_after);
            else {
              this.toast.success(done);
              this.announcer.announce(done);
            }
            this.load();
          },
          error: (err) => {
            this.clearingStatus.set(null);
            showHttpError(this.toast, err, `Failed to clear ${status} history`);
          },
        });
      });
  }

  retry(id: string, password?: string): void {
    const path = `/history/${id}/retry`;
    const request = password ? this.api.post(path, { password }) : this.api.post(path);
    request.subscribe({
      next: () => {
        this.load();
        this.toast.success('Retrying…');
      },
      error: (err) => showHttpError(this.toast, err, 'Failed to retry job'),
    });
  }

  retryWithPassword(entry: HistoryEntry): void {
    this.dialog
      .open<ArchivePasswordDialogComponent, ArchivePasswordDialogData, string | null>(
        ArchivePasswordDialogComponent,
        {
          data: {
            title: 'Retry with password',
            message: `Enter the archive password for ${entry.name}. Files that were kept are not downloaded again.`,
            confirmLabel: 'Retry',
          },
          width: '380px',
        },
      )
      .afterClosed()
      .subscribe((password) => {
        if (password) this.retry(entry.id, password);
      });
  }

  addToMedia(id: string): void {
    this.api.post(`/dav/add?id=${id}`).subscribe({
      next: () => this.toast.success('Queued for Media Library', 3000),
      error: (err) => showHttpError(this.toast, err, 'Failed to add to Media Library'),
    });
  }

  /** Delete one row into the undo window, with a toast that can bring it back. */
  remove(id: string): void {
    const name = this.entries().find((e) => e.id === id)?.name ?? 'entry';
    this.api.delete<TrashResult>(`/history/${id}`, { trash: 'true' }).subscribe({
      next: (result) => {
        if (this.selectedId() === id) this.closeDetails();
        this.load();
        this.offerUndo(`Deleted "${name}"`, [id], result?.purge_after);
      },
      error: (err) => showHttpError(this.toast, err, 'Failed to delete history entry'),
    });
  }

  /**
   * Show an undoable delete. Undo restores every id the server trashed; a
   * partial restore (its window closed between delete and click) is reported
   * rather than silently swallowed.
   */
  private offerUndo(message: string, ids: string[], purgeAfter?: string): void {
    this.announcer.announce(`${message}. Undo available.`);
    const duration = undoDuration(purgeAfter);
    if (duration === undefined) this.toast.undo(message, () => this.restore(ids));
    else this.toast.undo(message, () => this.restore(ids), { duration });
  }

  private restore(ids: string[]): void {
    this.api.post<RestoreResult>('/history/restore', { ids }).subscribe({
      next: (result) => {
        this.load();
        const restored = result?.restored?.length ?? 0;
        const failed = result?.failures?.length ?? 0;
        if (failed > 0) {
          const message = `Restored ${restored}, ${failed} could no longer be undone`;
          this.toast.error(message);
          this.announcer.announceError(message);
        } else {
          const done = `Restored ${restored} entr${restored === 1 ? 'y' : 'ies'}`;
          this.toast.success(done);
          this.announcer.announce(done);
        }
      },
      error: (err) => showHttpError(this.toast, err, 'Failed to undo history delete'),
    });
  }

  clearAll(): void {
    this.confirmSvc
      .confirm({
        title: 'Clear all history?',
        message: 'This permanently deletes every history entry. This cannot be undone.',
        confirmLabel: 'Clear all',
        danger: true,
      })
      .subscribe((ok) => {
        if (!ok) return;
        this.api.delete('/history').subscribe({
          next: () => {
            this.load();
            this.toast.success('History cleared');
          },
          error: (err) => showHttpError(this.toast, err, 'Failed to clear history'),
        });
      });
  }

  openOutput(e: HistoryEntry): void {
    // No server endpoint for "reveal in file manager"; surface the path.
    this.toast.info(e.output_dir || '(no output path recorded)', 5000);
  }

  /** Every entry matching the current filters, fetched page by page against a stable upper bound. */
  fetchAllMatching(): Observable<HistoryEntry[]> {
    const filters = this.filterParams();
    const fallbackBefore = new Date().toISOString();
    const page = (offset: number, before?: string) => {
      const params: Record<string, string> = {
        offset: String(offset),
        limit: String(EXPORT_PAGE_SIZE),
        ...filters,
      };
      if (before) params['before'] = before;
      return this.api.get<HistoryPage>('/history', params).pipe(
        map((r) => {
          const entries = r.entries || [];
          const snapshotBefore = before ?? entries[0]?.completed_at ?? fallbackBefore;
          return { offset, entries, total: r.total ?? 0, before: snapshotBefore };
        }),
      );
    };
    return page(0).pipe(
      expand((p) => {
        const next = p.offset + p.entries.length;
        return p.entries.length > 0 && next < p.total ? page(next, p.before) : EMPTY;
      }),
      reduce(
        (acc, p) => {
          for (const e of p.entries) {
            if (!acc.seen.has(e.id)) {
              acc.seen.add(e.id);
              acc.entries.push(e);
            }
          }
          return acc;
        },
        { seen: new Set<string>(), entries: [] as HistoryEntry[] },
      ),
      map((acc) => acc.entries),
    );
  }

  exportCsv(): void {
    if (this.exporting()) return;
    this.exporting.set(true);
    this.fetchAllMatching().subscribe({
      next: entries => {
        this.exporting.set(false);
        this.downloadCsv(entries);
      },
      error: () => {
        this.exporting.set(false);
        this.toast.error('Failed to export history', 3000);
      },
    });
  }

  private downloadCsv(entries: HistoryEntry[]): void {
    const rows = [['name', 'category', 'size_bytes', 'average_speed_bps', 'status', 'added_at', 'completed_at', 'error']];
    for (const e of entries) {
      rows.push([
        e.name, e.category || '', String(e.total_bytes), String(this.averageSpeed(e)), e.status,
        e.added_at, e.completed_at, e.error_message || '',
      ]);
    }
    const csv = rows.map(r => r.map(c => `"${(c || '').replace(/"/g, '""')}"`).join(',')).join('\n');
    const blob = new Blob([csv], { type: 'text/csv' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `rustnzb-history-${new Date().toISOString().slice(0, 10)}.csv`;
    a.click();
    URL.revokeObjectURL(url);
  }

  // ---- Formatting ----

  formatBytes(b: number): string {
    if (b === 0) return '0 B';
    const k = 1024;
    const s = ['B', 'KB', 'MB', 'GB', 'TB'];
    const i = Math.min(4, Math.floor(Math.log(b) / Math.log(k)));
    return (b / Math.pow(k, i)).toFixed(1) + ' ' + s[i];
  }

  averageSpeed(entry: HistoryEntry): number {
    if (entry.average_speed_bps != null) return entry.average_speed_bps;
    const seconds = (new Date(entry.completed_at).getTime() - new Date(entry.added_at).getTime()) / 1000;
    return seconds > 0 ? Math.round(entry.downloaded_bytes / seconds) : 0;
  }

  formatSpeed(bps: number): string {
    return `${this.formatBytes(bps)}/s`;
  }

  articleServed(entry: HistoryEntry): number {
    return entry.articles_served ?? entry.server_stats.reduce((total, server) => total + server.articles_downloaded, 0);
  }

  articleMissing(entry: HistoryEntry): number {
    return entry.articles_missing ?? entry.server_stats.reduce((total, server) => total + server.articles_failed, 0);
  }

  /** "by Sonarr, 21 Oct 2026 14:02": who removed a kept row via the SABnzbd API, and when. */
  clientRemovalText(removal: HistoryClientRemoval): string {
    const when = new Date(removal.removed_at);
    const stamp = isNaN(when.getTime()) ? removal.removed_at : when.toLocaleString();
    return `by ${removal.removed_by}, ${stamp}`;
  }

  availability(entry: HistoryEntry): string {
    const served = this.articleServed(entry);
    const total = served + this.articleMissing(entry);
    return total > 0 ? `${((served / total) * 100).toFixed(2)}%` : '—';
  }

  formatStageDuration(seconds: number | undefined): string {
    return seconds != null && Number.isFinite(seconds) ? this.formatShortDuration(seconds) : '—';
  }

  formatDuration(start: string, end: string): string {
    if (!start || !end) return '—';
    const ms = new Date(end).getTime() - new Date(start).getTime();
    if (ms <= 0) return '—';
    return this.formatShortDuration(ms / 1000);
  }

  formatShortDuration(secs: number): string {
    const h = Math.floor(secs / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = Math.floor(secs % 60);
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m ${s}s`;
    return `${s}s`;
  }

  relativeTime(d: string): string {
    if (!d) return '—';
    const diff = (Date.now() - new Date(d).getTime()) / 1000;
    if (diff < 60) return 'just now';
    if (diff < 3600) return `${Math.floor(diff / 60)} min ago`;
    if (diff < 86400) return `${Math.floor(diff / 3600)} h ago`;
    if (diff < 86400 * 2) return 'yesterday';
    return `${Math.floor(diff / 86400)} d ago`;
  }
}
