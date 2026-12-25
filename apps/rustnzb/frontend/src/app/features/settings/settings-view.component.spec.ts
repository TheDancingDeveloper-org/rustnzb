import '@angular/compiler';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Observable, of, throwError } from 'rxjs';
import { HttpHeaders, HttpResponse } from '@angular/common/http';

import { ApiService } from '../../core/services/api.service';
import {
  MAX_BACKUP_BYTES,
  SettingsViewComponent,
  filenameFromDisposition,
  splitList,
} from './settings-view.component';

const BACKUP_REPORT = {
  status: true,
  restored: false,
  backup: {
    backup_version: 1,
    created_at: '2026-10-20T09:00:00Z',
    app_version: '1.7.0',
    secrets_included: false,
  },
  summary: { server_count: 1, category_count: 2, rss_feed_count: 0, secrets_kept: 3, warnings: [] },
  restart_required: [],
};

function makeComponent(overrides: Record<string, ReturnType<typeof vi.fn>> = {}) {
  const api = {
    get: vi.fn((path: string) => {
      const values: Record<string, unknown> = {
        '/config/servers': [],
        '/config/servers/stats': [],
        '/config/categories': [],
        '/config/speed-limit': { speed_limit_bps: 123 },
        '/config/max-active-downloads': { max_active_downloads: 4 },
        '/config/history-retention': { retention: 14, keep_history_on_arr_delete: false },
        '/config/disk-guards': { min_free_space_bytes: 2 * 1024 ** 3, abort_hopeless: false },
        '/config/schedule': {
          enabled: false,
          rules: [],
          active_rule_ids: [],
          paused: false,
          speed_limit_bps: null,
          disabled_servers: [],
        },
        '/config/debug-logging': { enabled: false, effective: 'info', overridden: false },
        '/config/sabnzbd-api-key': { api_key: 'key' },
        '/status': { webdav_available: false, webdav_enabled: false },
        '/config': {
          general: {
            data_dir: '/data',
            incomplete_dir: '/incomplete',
            complete_dir: '/complete',
            watch_dir: null,
            listen_addr: '0.0.0.0',
            port: 8080,
            direct_unpack: true,
            scripts_dir: null,
          },
          par2: { defer_volumes: true, trust_inflight_verify: true },
        },
        '/config/restart-pending': { restart_required: [] },
      };
      return of(values[path]);
    }),
    post: vi.fn(() => of({ api_key: 'rotated' })),
    put: vi.fn(() => of({})),
    delete: vi.fn(() => of({})),
    getText: vi.fn(() =>
      of(
        new HttpResponse({
          body: 'masked = true',
          headers: new HttpHeaders({
            'Content-Disposition': 'attachment; filename="rustnzb-backup-20261020T090000Z.toml"',
          }),
        }),
      ),
    ),
    postText: vi.fn(() => of(BACKUP_REPORT)),
    ...overrides,
  };
  const snack = { open: vi.fn(), success: vi.fn(), info: vi.fn(), error: vi.fn(), undo: vi.fn() };
  const confirm = { confirm: vi.fn(() => of(true)) };
  const theme = { set: vi.fn() };
  const notifications = { enabled: vi.fn(() => false), supported: true, permission: vi.fn(() => 'default'), setEnabled: vi.fn() };
  return {
    component: new SettingsViewComponent(api as unknown as ApiService, snack as never, confirm as never, theme as never, notifications as never),
    api,
    snack,
    confirm,
    theme,
  };
}

describe('SettingsViewComponent', () => {
  it('loads server, category, status, directory, and general settings on initialization', () => {
    const { component, api } = makeComponent();
    component.ngOnInit();

    expect(api.get).toHaveBeenCalledWith('/config/servers');
    expect(api.get).toHaveBeenCalledWith('/config/disk-guards');
    expect(component.speedLimit).toBe(123);
    expect(component.maxActiveDownloads).toBe(4);
    expect(component.minFreeSpaceGB).toBe(2);
    expect(component.abortHopeless).toBe(false);
    expect(component.dirs()?.complete_dir).toBe('/complete');
  });

  it('validates a server host before save and clears blank credentials from API payloads', () => {
    const { component, api, snack } = makeComponent();
    component.ngOnInit();
    component.addServer();
    component.saveServer();
    expect(api.post).not.toHaveBeenCalled();
    expect(snack.info).toHaveBeenCalledWith('Host is required');

    component.editingServer = { ...component.editingServer!, host: 'news.example', username: '', password: '' };
    component.saveServer();
    expect(api.post).toHaveBeenCalledWith('/config/servers', expect.objectContaining({ host: 'news.example', username: null, password: null }));
  });

  it('surfaces settings save failures and rotates SAB API keys after confirmation', () => {
    const { component, api, snack, confirm } = makeComponent({
      put: vi.fn(() => throwError(() => new Error('offline'))),
    });
    component.ngOnInit();
    component.speedLimit = 999;
    component.saveSpeedLimit();
    expect(snack.open).toHaveBeenCalledWith('Failed to save speed limit', 'Close', { duration: 5000 });

    component.rotateSabApiKey();
    expect(confirm.confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Rotate SABnzbd API key?' }));
    expect(api.post).toHaveBeenCalledWith('/config/sabnzbd-api-key/rotate', {});
    expect(component.sabApiKey).toBe('rotated');
    expect(component.showSabApiKey).toBe(true);
  });

  it('shows the server explanation when a settings save is rejected', () => {
    const { component, snack } = makeComponent({
      put: vi.fn(() =>
        throwError(() => ({
          status: 400,
          error: { error_kind: 'bad_request', human_readable: 'speed_limit_bps must be >= 0', status: 400 },
        })),
      ),
    });
    component.ngOnInit();
    component.saveSpeedLimit();
    expect(snack.open).toHaveBeenCalledWith(
      'Failed to save speed limit: speed_limit_bps must be >= 0',
      'Close',
      { duration: 5000 },
    );
  });

  it('does not save any setting before its load has succeeded', () => {
    const { component, api, confirm } = makeComponent();
    component.speedLimit = 999;
    component.saveSpeedLimit();
    component.saveDiskGuards();
    component.saveDebugLogging();
    component.saveRetention();
    component.saveMaxActive();
    component.saveCategory();
    component.saveServer();
    component.saveDavConfig();
    component.saveSchedule();
    component.rotateSabApiKey();

    expect(api.put).not.toHaveBeenCalled();
    expect(api.post).not.toHaveBeenCalled();
    expect(confirm.confirm).not.toHaveBeenCalled();
    expect(component.canSave('speedLimit')).toBe(false);
    expect(component.canSave('schedule')).toBe(false);
    expect(component.loadFailure('speedLimit')).toBeNull();
  });

  it('shows a load failure and keeps Save blocked, so defaults never overwrite the real config', () => {
    const { component, api, snack } = makeComponent();
    failGet(api, '/config/disk-guards');
    component.ngOnInit();

    expect(component.loadFailure('diskGuards')).toBe('Failed to load disk guards');
    expect(component.canSave('diskGuards')).toBe(false);
    expect(component.canSave('speedLimit')).toBe(true);

    component.saveDiskGuards();
    expect(api.put).not.toHaveBeenCalledWith('/config/disk-guards', expect.anything());
    expect(snack.open).not.toHaveBeenCalled();
  });

  it('unblocks Save once a retry of the failed load succeeds', () => {
    const { component, api } = makeComponent();
    const restore = failGet(api, '/config/disk-guards');
    component.ngOnInit();

    restore();
    component.loadDiskGuards();
    expect(component.loadFailure('diskGuards')).toBeNull();
    expect(component.canSave('diskGuards')).toBe(true);
    expect(component.minFreeSpaceGB).toBe(2);

    component.saveDiskGuards();
    expect(api.put).toHaveBeenCalledWith('/config/disk-guards', {
      min_free_space_bytes: 2 * 1024 ** 3,
      abort_hopeless: false,
    });
  });

  it('does not rotate the SAB API key when its current value failed to load', () => {
    const { component, api, confirm } = makeComponent();
    failGet(api, '/config/sabnzbd-api-key');
    component.ngOnInit();

    expect(component.loadFailure('sabApiKey')).toBe('Failed to load SABnzbd API key');
    component.rotateSabApiKey();
    expect(confirm.confirm).not.toHaveBeenCalled();
    expect(api.post).not.toHaveBeenCalledWith('/config/sabnzbd-api-key/rotate', {});
  });

  it('blocks Media Library saves when the DAV config failed to load', () => {
    const { component, api } = makeComponent();
    const load = api.get.getMockImplementation() as (p: string) => Observable<unknown>;
    api.get.mockImplementation((path: string) => {
      if (path === '/status') return of({ webdav_available: true, webdav_enabled: true });
      if (path === '/config/dav') return throwError(() => new Error('offline'));
      return load(path);
    });
    component.ngOnInit();

    expect(component.loadFailure('dav')).toBe('Failed to load Media Library settings');
    component.saveDavConfig();
    expect(api.put).not.toHaveBeenCalledWith('/config/dav', expect.anything());
  });

  it('loads the schedule and shows which rules are active now', () => {
    const { component, api } = makeComponent({
      get: vi.fn((path: string) => {
        if (path === '/config/schedule') {
          return of({
            enabled: true,
            rules: [
              {
                id: 'quiet',
                name: 'Quiet hours',
                days: ['mon', 'monday', 'tue'],
                start: '22:00',
                end: '06:00',
                action: 'pause',
                speed_limit_bps: 0,
                servers: [],
              },
            ],
            active_rule_ids: ['quiet'],
            paused: true,
            speed_limit_bps: null,
            disabled_servers: [],
          });
        }
        if (path === '/config/servers') return of([]);
        if (path === '/config/categories' || path === '/config/servers/stats') return of([]);
        if (path === '/status') return of({ webdav_available: false, webdav_enabled: false });
        if (path === '/config') return of({ general: {} });
        return of({});
      }),
    });
    component.ngOnInit();

    expect(api.get).toHaveBeenCalledWith('/config/schedule');
    expect(component.schedule.rules[0].days).toEqual(['mon', 'tue']);
    expect(component.scheduleActiveNow()).toBe(true);
    expect(component.activeScheduleRules().map((rule) => rule.name)).toEqual(['Quiet hours']);
    expect(component.actionLabel('pause')).toBe('pause');
    expect(component.unsavedSections()).toEqual([]);
  });

  it('validates a draft schedule rule before saving and names the offending row', () => {
    const { component, api, snack } = makeComponent();
    component.ngOnInit();

    component.addScheduleRule();
    expect(component.canSave('schedule')).toBe(true);
    expect(component.schedule.rules[0].days).toEqual(['mon', 'tue', 'wed', 'thu', 'fri']);
    expect(component.scheduleProblem()).toBeNull();

    component.schedule.rules[0].start = '25:00';
    expect(component.ruleProblem(component.schedule.rules[0])).toContain('Start must be HH:MM');
    expect(component.scheduleProblem()).toBe('Rule 1: Start must be HH:MM (00:00 to 23:59).');
    component.saveSchedule();
    expect(api.put).not.toHaveBeenCalledWith('/config/schedule', expect.anything());
    expect(snack.error).toHaveBeenCalledWith(
      'Rule 1: Start must be HH:MM (00:00 to 23:59).',
      4000,
    );

    component.schedule.rules[0].start = '22:00';
    component.schedule.rules[0].end = '22:00';
    expect(component.ruleProblem(component.schedule.rules[0])).toContain('must differ');

    component.schedule.rules[0].action = 'disable_servers';
    component.schedule.rules[0].end = '06:00';
    expect(component.ruleProblem(component.schedule.rules[0])).toContain('at least one server');
    component.toggleScheduleServer(component.schedule.rules[0], 'primary', {
      target: { checked: true },
    } as unknown as Event);
    expect(component.scheduleProblem()).toBeNull();
  });

  it('saves the schedule and takes the ids and live status from the response', () => {
    const put = vi.fn(() =>
      of({
        enabled: true,
        rules: [
          {
            id: 'assigned',
            name: 'Off peak',
            days: ['sat', 'sun'],
            start: '00:00',
            end: '24:00',
            action: 'speed_limit',
            speed_limit_bps: 1_000_000,
            servers: [],
          },
        ],
        active_rule_ids: ['assigned'],
        paused: false,
        speed_limit_bps: 1_000_000,
        disabled_servers: [],
      }),
    );
    const { component, api, snack } = makeComponent({ put });
    component.ngOnInit();

    component.schedule.enabled = true;
    component.addScheduleRule();
    component.schedule.rules[0].name = '  Off peak  ';
    component.schedule.rules[0].days = ['sat', 'sun'];
    component.schedule.rules[0].start = '00:00';
    component.schedule.rules[0].end = '24:00';
    component.schedule.rules[0].action = 'speed_limit';
    component.schedule.rules[0].speed_limit_bps = 1_000_000;
    component.saveSchedule();

    expect(api.put).toHaveBeenCalledWith('/config/schedule', {
      enabled: true,
      rules: [
        {
          id: '',
          name: 'Off peak',
          days: ['sat', 'sun'],
          start: '00:00',
          end: '24:00',
          action: 'speed_limit',
          speed_limit_bps: 1_000_000,
          servers: [],
        },
      ],
    });
    expect(component.schedule.rules[0].id).toBe('assigned');
    expect(component.scheduleActiveNow()).toBe(true);
    expect(component.formatSpeedValue(component.schedule.speed_limit_bps)).toContain('/s');
    expect(snack.success).toHaveBeenCalledWith('Schedule saved');
    expect(component.hasUnsavedChanges()).toBe(false);
  });

  it('shows an unlimited schedule window as unlimited rather than a zero cap', () => {
    const { component } = makeComponent();
    // `0` is an explicit unlimited window; `null` means no scheduled cap.
    // Neither may render as "0 B/s", which reads as a cap that stops
    // every download.
    expect(component.formatSpeedValue(0)).toBe('unlimited');
    expect(component.formatSpeedValue(null)).toBe('unlimited');
    expect(component.formatSpeedValue(2 * 1024 * 1024)).toBe('2.0 MB/s');
  });

  it('keeps schedule edits dirty when the save fails and blocks saving after a failed load', () => {
    const { component, snack } = makeComponent({
      put: vi.fn(() => throwError(() => new Error('offline'))),
    });
    component.ngOnInit();
    component.addScheduleRule();
    component.schedule.rules[0].start = '23:00';
    expect(component.unsavedSections()).toEqual(['schedule']);
    component.saveSchedule();
    expect(component.unsavedSections()).toEqual(['schedule']);
    expect(snack.open).toHaveBeenCalledWith('Failed to save the schedule', 'Close', {
      duration: 5000,
    });

    const { component: blocked, api: blockedApi } = makeComponent();
    failGet(blockedApi, '/config/schedule');
    blocked.ngOnInit();
    expect(blocked.loadFailure('schedule')).toBe('Failed to load the schedule');
    blocked.saveSchedule();
    expect(blockedApi.put).not.toHaveBeenCalledWith('/config/schedule', expect.anything());
  });

  it('surfaces a failed status load as a toast', () => {
    const { component, api, snack } = makeComponent();
    failGet(api, '/status');
    component.ngOnInit();

    expect(snack.open).toHaveBeenCalledWith('Failed to load server status', 'Close', { duration: 5000 });
  });
});

/**
 * Make one GET path fail, leaving the other paths answering as the default fixture does.
 * Returns the function that puts the fixture back.
 */
function failGet(api: { get: ReturnType<typeof vi.fn> }, path: string): () => void {
  const answer = api.get.getMockImplementation() as (p: string) => Observable<unknown>;
  api.get.mockImplementation((p: string) => (p === path ? throwError(() => new Error('offline')) : answer(p)));
  return () => api.get.mockImplementation(answer);
}

describe('SettingsViewComponent unsaved changes', () => {
  it('loads and saves the keep-History-on-*arr-delete setting with retention', () => {
    const { component, api } = makeComponent();
    component.ngOnInit();
    expect(component.historyRetention).toBe(14);
    expect(component.keepHistoryOnArrDelete).toBe(false);

    component.keepHistoryOnArrDelete = true;
    expect(component.unsavedSections()).toEqual(['historyRetention']);
    component.saveRetention();
    expect(api.put).toHaveBeenCalledWith('/config/history-retention', {
      retention: 14,
      keep_history_on_arr_delete: true,
    });
    expect(component.hasUnsavedChanges()).toBe(false);
  });

  it('is clean after load and dirty after an edit', () => {
    const { component } = makeComponent();
    component.ngOnInit();
    expect(component.hasUnsavedChanges()).toBe(false);

    component.speedLimit = 999;
    expect(component.unsavedSections()).toEqual(['speedLimit']);
    component.speedLimit = 123;
    expect(component.hasUnsavedChanges()).toBe(false);
  });

  it('becomes clean once the save succeeds', () => {
    const { component } = makeComponent();
    component.ngOnInit();
    component.abortHopeless = true;
    expect(component.unsavedSections()).toEqual(['diskGuards']);
    component.saveDiskGuards();
    expect(component.hasUnsavedChanges()).toBe(false);
  });

  it('stays dirty when the save fails', () => {
    const { component } = makeComponent({ put: vi.fn(() => throwError(() => new Error('offline'))) });
    component.ngOnInit();
    component.maxActiveDownloads = 9;
    component.saveMaxActive();
    expect(component.unsavedSections()).toEqual(['maxActive']);
  });

  it('rejects concurrent job limits outside 1-100 without sending a request', () => {
    const { component, api, snack } = makeComponent();
    component.ngOnInit();
    for (const invalid of [0, -1, 101, 2.5, Number.NaN]) {
      component.maxActiveDownloads = invalid;
      expect(component.maxActiveValid()).toBe(false);
      component.saveMaxActive();
    }
    expect(api.put).not.toHaveBeenCalled();
    expect(snack.error).toHaveBeenCalledWith(
      'Concurrent jobs must be a whole number between 1 and 100',
    );
    component.maxActiveDownloads = 100;
    expect(component.maxActiveValid()).toBe(true);
    component.saveMaxActive();
    expect(api.put).toHaveBeenCalledWith('/config/max-active-downloads', {
      max_active_downloads: 100,
    });
  });

  it('keeps edits made while a save is in flight unsaved', () => {
    let finish!: () => void;
    const put = vi.fn(
      () =>
        new Observable((sub) => {
          finish = () => {
            sub.next({});
            sub.complete();
          };
        }),
    );
    const { component } = makeComponent({ put });
    component.ngOnInit();
    component.historyRetention = 30;
    component.saveRetention();
    component.historyRetention = 60;
    finish();
    expect(component.unsavedSections()).toEqual(['historyRetention']);
  });

  it('does not treat a form whose load failed as dirty', () => {
    const { component } = makeComponent({
      get: vi.fn((path: string) =>
        path === '/config/speed-limit' ? throwError(() => new Error('down')) : of(path.endsWith('servers') || path.endsWith('categories') || path.endsWith('stats') ? [] : {}),
      ),
    });
    component.ngOnInit();
    component.speedLimit = 5;
    expect(component.unsavedSections()).not.toContain('speedLimit');
  });

  it('counts an open server or category editor as unsaved', () => {
    const { component } = makeComponent();
    component.ngOnInit();
    component.addServer();
    component.addCategory();
    expect(component.unsavedSections()).toEqual(['server', 'category']);
    component.cancelServerEdit();
    component.cancelCategoryEdit();
    expect(component.hasUnsavedChanges()).toBe(false);
  });

  it('asks the browser to confirm unload only when dirty', () => {
    const { component } = makeComponent();
    component.ngOnInit();
    const clean = { preventDefault: vi.fn() } as unknown as BeforeUnloadEvent;
    component.onBeforeUnload(clean);
    expect(clean.preventDefault).not.toHaveBeenCalled();

    component.speedLimit = 1;
    const dirty = { preventDefault: vi.fn() } as unknown as BeforeUnloadEvent;
    component.onBeforeUnload(dirty);
    expect(dirty.preventDefault).toHaveBeenCalled();
  });
});

describe('SettingsViewComponent backup & restore', () => {
  let saved: { filename: string; text: string } | null;
  let click: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    saved = null;
    click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (
      this: HTMLAnchorElement,
    ) {
      saved = { filename: this.download, text: String((this as unknown as { __text?: string }).__text ?? '') };
    });
    URL.createObjectURL = vi.fn(() => 'blob:backup');
    URL.revokeObjectURL = vi.fn();
  });

  afterEach(() => {
    click.mockRestore();
  });

  it('downloads a masked backup by default and never asks for secrets', () => {
    const { component, api, snack } = makeComponent();
    component.ngOnInit();

    component.downloadBackup();

    expect(api.getText).toHaveBeenCalledWith('/config/backup', undefined);
    expect(snack.info).toHaveBeenCalledWith('Backup downloaded');
    // The name comes from the server, not from a guess on the client.
    expect(saved?.filename).toBe('rustnzb-backup-20261020T090000Z.toml');
  });

  it('asks for secrets only when the operator opts in', () => {
    const { component, api } = makeComponent();
    component.ngOnInit();
    component.backupIncludeSecrets = true;

    component.downloadBackup();

    expect(api.getText).toHaveBeenCalledWith('/config/backup', { secrets: 'true' });
  });

  it('surfaces a failed download', () => {
    const { component, snack } = makeComponent({
      getText: vi.fn(() => throwError(() => new Error('offline'))),
    });
    component.ngOnInit();

    component.downloadBackup();

    expect(snack.open).toHaveBeenCalledWith('Failed to download backup', 'Close', { duration: 5000 });
    expect(component.backupBusy).toBe(false);
  });

  it('will not enable Restore until a preview of the current file has succeeded', () => {
    const { component } = makeComponent();
    component.ngOnInit();
    expect(component.backupPreviewMatchesFile).toBe(false);

    component.backupText = '[backup]\nbackup_version = 1\n[config]\n';
    expect(component.backupPreviewMatchesFile).toBe(false);

    component.previewBackup();
    expect(component.backupPreviewMatchesFile).toBe(true);
    expect(component.backupPreview?.summary.secrets_kept).toBe(3);

    // A different file invalidates the preview, so a stale one cannot be restored.
    component.backupText = '[backup]\nbackup_version = 1\n[config]\n# edited\n';
    expect(component.backupPreviewMatchesFile).toBe(false);
  });

  it('reports the server’s refusal without enabling restore', () => {
    const { component, api, snack } = makeComponent({
      postText: vi.fn(() =>
        throwError(() => ({
          status: 400,
          error: { human_readable: 'general.port must be 1-65535' },
        })),
      ),
    });
    component.ngOnInit();
    component.backupText = '[backup]\nbackup_version = 1\n[config]\n';

    component.previewBackup();

    expect(component.backupPreview).toBeNull();
    expect(component.backupPreviewMatchesFile).toBe(false);
    expect(component.backupError).toBe('This backup was refused: general.port must be 1-65535');
    expect(snack.open).toHaveBeenCalledWith(
      'This backup was refused: general.port must be 1-65535',
      'Close',
      { duration: 5000 },
    );
  });

  it('restores only after confirmation, then refetches the settings it replaced', () => {
    const restored = {
      ...BACKUP_REPORT,
      restored: true,
      restart_required: ['general.port'],
    };
    const { component, api, confirm, snack } = makeComponent({
      postText: vi.fn((path: string) => of(path.endsWith('/restore') ? restored : BACKUP_REPORT)),
    });
    component.ngOnInit();
    component.backupText = '[backup]\nbackup_version = 1\n[config]\n';
    component.previewBackup();
    const getsBefore = api.get.mock.calls.length;

    component.restoreBackup();

    expect(confirm.confirm).toHaveBeenCalledWith(
      expect.objectContaining({ title: 'Restore this configuration?', danger: true }),
    );
    expect(api.postText).toHaveBeenCalledWith('/config/backup/restore', component.backupText);
    expect(api.get.mock.calls.length).toBeGreaterThan(getsBefore);
    expect(snack.info).toHaveBeenCalledWith(
      'Configuration restored. Restart to apply: general.port',
      6000,
    );
  });

  it('does not restore when the confirmation is declined', () => {
    const { component, api, confirm } = makeComponent({
      postText: vi.fn(() => of(BACKUP_REPORT)),
    });
    confirm.confirm = vi.fn(() => of(false));
    component.ngOnInit();
    component.backupText = '[backup]\nbackup_version = 1\n[config]\n';
    component.previewBackup();

    component.restoreBackup();

    expect(api.postText).toHaveBeenCalledTimes(1);
    expect(api.postText).toHaveBeenCalledWith('/config/backup/preview', component.backupText);
  });

  it('does not restore a file it has not previewed', () => {
    const { component, api, confirm } = makeComponent();
    component.ngOnInit();
    component.backupText = '[backup]\nbackup_version = 1\n';

    component.restoreBackup();

    expect(confirm.confirm).not.toHaveBeenCalled();
    expect(api.postText).not.toHaveBeenCalled();
  });

  it('refuses an oversized file before sending it', () => {
    const { component, api } = makeComponent();
    component.ngOnInit();
    const file = new File(['x'], 'huge.toml');
    Object.defineProperty(file, 'size', { value: MAX_BACKUP_BYTES + 1 });

    component.chooseBackupFile({ target: { files: [file] } } as unknown as Event);

    expect(component.backupError).toContain('larger than');
    expect(component.backupText).toBe('');
    expect(api.postText).not.toHaveBeenCalled();
  });

  it('surfaces a failed restore and keeps the preview so it can be retried', () => {
    const { component, snack } = makeComponent({
      postText: vi.fn((path: string) =>
        path.endsWith('/restore') ? throwError(() => new Error('offline')) : of(BACKUP_REPORT),
      ),
    });
    component.ngOnInit();
    component.backupText = '[backup]\nbackup_version = 1\n[config]\n';
    component.previewBackup();

    component.restoreBackup();

    expect(component.backupPreview).not.toBeNull();
    expect(component.backupError).toBe('Restore failed');
    expect(snack.open).toHaveBeenCalledWith('Restore failed', 'Close', { duration: 5000 });
  });
});

describe('filenameFromDisposition', () => {
  it('reads quoted and bare names', () => {
    expect(filenameFromDisposition('attachment; filename="backup.toml"')).toBe('backup.toml');
    expect(filenameFromDisposition('attachment; filename=backup.toml')).toBe('backup.toml');
    expect(filenameFromDisposition(null)).toBeNull();
    expect(filenameFromDisposition('inline')).toBeNull();
  });

  describe('editable paths, post-processing and network (WI-2079)', () => {
    it('fills the path and network forms from /config, with data_dir read-only', () => {
      const { component } = makeComponent();
      component.ngOnInit();
      expect(component.pathsForm).toEqual({ complete_dir: '/complete', incomplete_dir: '/incomplete', watch_dir: '' });
      expect(component.networkForm).toEqual({ listen_addr: '0.0.0.0', port: 8080 });
      expect(component.canSave('paths')).toBe(true);
      expect('data_dir' in component.pathsForm).toBe(false);
    });

    it('saves paths through the general settings API and marks the form saved', () => {
      const { component, api } = makeComponent();
      component.ngOnInit();
      component.pathsForm.complete_dir = ' /mnt/media ';
      expect(component.unsavedSections()).toContain('paths');
      component.savePaths();
      expect(api.put).toHaveBeenCalledWith('/config/general', {
        complete_dir: '/mnt/media',
        incomplete_dir: '/incomplete',
        watch_dir: '',
      });
      expect(component.unsavedSections()).not.toContain('paths');
    });

    it('blocks saving when the config failed to load (WI-1707 guard)', () => {
      const { component, api } = makeComponent({
        get: vi.fn((path: string) =>
          path === '/config' ? throwError(() => ({ status: 500, error: { human_readable: 'boom' } })) : of({ restart_required: [] }),
        ),
      });
      component.loadDirs();
      expect(component.canSave('paths')).toBe(false);
      expect(component.canSave('network')).toBe(false);
      expect(component.loadFailure('postproc')).toBeTruthy();
      component.savePaths();
      component.saveNetwork();
      component.savePostproc();
      expect(api.put).not.toHaveBeenCalled();
    });

    it('shows a pending restart from the save response', () => {
      const { component, snack } = makeComponent({
        put: vi.fn(() => of({ status: true, restart_required: ['general.port'] })),
      });
      component.ngOnInit();
      component.networkForm.listen_addr = '127.0.0.1';
      component.networkForm.port = 9191;
      component.saveNetwork();
      expect(component.restartPending()).toEqual(['general.port']);
      expect(snack.success).toHaveBeenCalled();
    });

    it('refuses an out-of-range port before calling the API', () => {
      const { component, api } = makeComponent();
      component.ngOnInit();
      component.networkForm.port = 0;
      component.saveNetwork();
      expect(api.put).not.toHaveBeenCalled();
    });

    it('confirms a non-loopback bind and sends confirm_exposure', () => {
      const { component, api, confirm } = makeComponent();
      component.ngOnInit();
      component.networkForm.listen_addr = '0.0.0.0';
      component.saveNetwork();
      expect(confirm.confirm).toHaveBeenCalledWith(expect.objectContaining({ title: 'Expose rustnzb on the network?' }));
      expect(api.put).toHaveBeenCalledWith('/config/general', {
        listen_addr: '0.0.0.0',
        port: 8080,
        confirm_exposure: true,
      });
    });

    it('saves a loopback bind without the exposure confirmation', () => {
      const { component, api, confirm } = makeComponent();
      component.ngOnInit();
      component.networkForm.listen_addr = '127.0.0.1';
      component.saveNetwork();
      expect(confirm.confirm).not.toHaveBeenCalled();
      expect(api.put).toHaveBeenCalledWith('/config/general', {
        listen_addr: '127.0.0.1',
        port: 8080,
        confirm_exposure: false,
      });
    });

    it('surfaces the server path error (e.g. not mounted)', () => {
      const { component, snack } = makeComponent({
        put: vi.fn(() =>
          throwError(() => ({ status: 400, error: { human_readable: 'invalid `complete_dir`: `/x` does not exist in the container' } })),
        ),
      });
      component.ngOnInit();
      component.pathsForm.complete_dir = '/x';
      component.savePaths();
      expect(snack.open).toHaveBeenCalled();
      expect(component.unsavedSections()).toContain('paths');
    });

    it('warns about *arr path mappings only when a category folder changes, and sends cleanup rules', () => {
      const { component, api } = makeComponent();
      component.ngOnInit();
      component.editCategory({ name: 'tv', output_dir: '/tv', post_processing: 3, cleanup_patterns: ['*.nfo'] });
      expect(component.categoryOutputChanged()).toBe(false);
      component.editingCategory!.output_dir = '/media/tv';
      expect(component.categoryOutputChanged()).toBe(true);
      component.categoryExtText = 'exe, lnk';
      component.saveCategory();
      expect(api.put).toHaveBeenCalledWith(
        '/config/categories/tv',
        expect.objectContaining({ output_dir: '/media/tv', cleanup_patterns: ['*.nfo'], unwanted_extensions: ['exe', 'lnk'] }),
      );
    });

    it('splits comma and newline lists', () => {
      expect(splitList(' a, b\n,c ,, ')).toEqual(['a', 'b', 'c']);
    });
  });
});
