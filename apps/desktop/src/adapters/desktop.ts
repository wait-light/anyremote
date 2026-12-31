import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { z } from 'zod';
import type {
  AppSettingsGateway,
  ClientGateway,
  ClipboardExchange,
  LocalServerGateway,
  RemoteProfiles,
  SettingsTab,
  WindowAssets,
} from '../domain/gateway';
import {
  appSettingsSchema,
  snapshotSchema,
  assetKindSchema,
  artworkSchema,
  inspectedCredentialSchema,
  localServerSnapshotSchema,
  microphoneDeviceSchema,
  remoteProfileSchema,
  remoteSearchResultsSchema,
  type RemoteLaunchTarget,
  type DirectorySnapshot,
  type MediaAction,
  type Progress,
} from '../domain/model';

export class DesktopGateway implements ClientGateway {
  readonly environment = 'desktop' as const;
  readonly remotes: RemoteProfiles = {
    list: async () =>
      z.array(remoteProfileSchema).parse(await invoke('list_remote_profiles')),
    save: async ({ id, ...draft }) =>
      remoteProfileSchema.parse(
        await invoke('save_remote_profile', { id, draft }),
      ),
    pair: async (draft) =>
      remoteProfileSchema.parse(await invoke('pair_remote_profile', { draft })),
    inspectIdentity: async (path) =>
      inspectedCredentialSchema.parse(
        await invoke('inspect_remote_identity', { path }),
      ),
    remove: (id) => invoke('remove_remote_profile', { id }),
    connect: (id) => invoke('connect_remote_profile', { id }),
    disconnect: (id) => invoke('disconnect_remote_profile', { id }),
    pickIdentity: () => invoke('pick_remote_identity'),
    switchViewMode: (id, mode, targetId) =>
      invoke('switch_remote_view_mode', { id, mode, targetId }),
  };
  readonly localServer: LocalServerGateway = {
    snapshot: async () =>
      localServerSnapshotSchema.parse(
        await invoke('get_local_server_snapshot'),
      ),
    saveConfig: async (draft) =>
      localServerSnapshotSchema.parse(
        await invoke('save_local_server_config', { draft }),
      ),
    generatePairingCode: async () =>
      localServerSnapshotSchema.parse(
        await invoke('generate_local_pairing_code'),
      ),
    clearPairingCode: async () =>
      localServerSnapshotSchema.parse(await invoke('clear_local_pairing_code')),
    exportPairingBundle: (deviceName) =>
      invoke<string | null>('export_local_pairing_bundle', { deviceName }),
    revokeClient: async (clientId) =>
      localServerSnapshotSchema.parse(
        await invoke('revoke_local_authorized_client', { clientId }),
      ),
    disconnectClients: async () =>
      localServerSnapshotSchema.parse(
        await invoke('disconnect_local_server_clients'),
      ),
    controlSession: async (action) =>
      localServerSnapshotSchema.parse(
        await invoke('control_local_server_session', { action }),
      ),
    setupService: async (draft) =>
      localServerSnapshotSchema.parse(
        await invoke('setup_local_server_service', { draft }),
      ),
    resetService: async () =>
      localServerSnapshotSchema.parse(
        await invoke('reset_local_server_service'),
      ),
    openPrivacySettings: (pane) =>
      invoke('open_macos_privacy_settings', { pane }),
    installVirtualHid: async () =>
      localServerSnapshotSchema.parse(
        await invoke('install_macos_virtual_hid'),
      ),
    subscribeOpen: async (listener) =>
      listen('open-local-server', () => listener()),
    subscribeChanged: async (listener) =>
      listen('local-server-changed', () => listener()),
  };
  readonly settings: AppSettingsGateway = {
    get: async () => appSettingsSchema.parse(await invoke('get_app_settings')),
    update: async (update) =>
      appSettingsSchema.parse(await invoke('set_app_settings', { update })),
    listMicrophones: async () =>
      z
        .array(microphoneDeviceSchema)
        .parse(await invoke('list_local_microphones')),
    subscribe: async (listener) =>
      listen<unknown>('app-settings-changed', (event) => {
        const parsed = appSettingsSchema.safeParse(event.payload);
        if (parsed.success) listener(parsed.data);
      }),
    setShortcutRecording: async (active) => {
      await invoke('set_shortcut_recording', { active });
    },
    subscribeShortcutRecord: async ({ onRecorded, onCancelled, onInvalid }) => {
      const [unRec, unCancel, unInv] = await Promise.all([
        listen<unknown>('launcher-shortcut-recorded', (event) => {
          if (typeof event.payload === 'string') onRecorded(event.payload);
        }),
        listen('launcher-shortcut-record-cancelled', () => onCancelled()),
        listen<unknown>('launcher-shortcut-record-invalid', (event) => {
          if (typeof event.payload === 'string') onInvalid(event.payload);
        }),
      ]);
      return () => {
        unRec();
        unCancel();
        unInv();
      };
    },
  };
  async setMicrophone(token: string, enabled: boolean): Promise<void> {
    await invoke('set_remote_microphone', { token, enabled });
  }
  async setSessionAudio(backendId: string, enabled: boolean): Promise<void> {
    await invoke('set_remote_session_audio', { backendId, enabled });
  }
  async setSessionMicrophone(
    backendId: string,
    enabled: boolean,
  ): Promise<void> {
    await invoke('set_remote_session_microphone', { backendId, enabled });
  }
  async setTrayIconMapped(iconId: string, mapped: boolean): Promise<void> {
    await invoke('set_remote_tray_icon_mapped', { iconId, mapped });
  }
  async activateTrayIcon(
    iconId: string,
    click: 'primary' | 'context',
  ): Promise<void> {
    await invoke('activate_remote_tray_icon', { iconId, click });
  }
  readonly clipboard: ClipboardExchange = {
    start: (token, operation, action) =>
      invoke('exchange_clipboard', { token, operation, action }),
    cancel: (token, operation) =>
      invoke('cancel_exchange', { token, operation }),
  };
  readonly windowAssets: WindowAssets = {
    read: async (windowId, kind) =>
      artworkSchema.parse(
        await invoke('read_window_asset', { windowId, kind }),
      ),
    subscribe: async (listener) =>
      listen<unknown>('window-asset-changed', (event) => {
        const changed = z
          .tuple([z.string(), assetKindSchema])
          .safeParse(event.payload);
        if (changed.success) listener(...changed.data);
      }),
  };

  async runRemoteCommand(token: string): Promise<void> {
    await invoke('run_remote_command', { token });
  }

  async searchApplications(scope: string, query: string) {
    return remoteSearchResultsSchema.parse(
      await invoke('search_remote_applications', { scope, query }),
    );
  }

  async launchApplication(scope: string, target: RemoteLaunchTarget) {
    const receipt = await invoke<string>('launch_remote_application', {
      scope,
      target,
    });
    return this.presentedWindow(receipt);
  }

  private presentedWindow(receipt: string) {
    return { focus: () => invoke<void>('focus_presented_window', { receipt }) };
  }

  async snapshot() {
    return snapshotSchema.parse(await invoke('directory_snapshot'));
  }
  async showLibrary() {
    await invoke('show_library');
  }

  async setLauncherPage(page: 'search' | 'remotes') {
    await invoke('set_launcher_page', { page });
  }

  async isUacPromptActive() {
    return Boolean(await invoke<boolean>('is_uac_prompt_active'));
  }

  async dismissLauncher() {
    await invoke('dismiss_launcher');
  }

  async subscribeLauncherActivation(listener: () => void) {
    return listen('launcher-activated', listener);
  }

  async subscribeLauncherVisibility(listener: (visible: boolean) => void) {
    return listen<unknown>('launcher-visibility', (event) => {
      if (typeof event.payload === 'boolean') {
        listener(event.payload);
      }
    });
  }

  async isLauncherVisible() {
    return Boolean(await invoke<boolean>('is_launcher_visible'));
  }

  async subscribeFocusRemote(listener: (backendId: string) => void) {
    return listen<unknown>('focus-remote', (event) => {
      if (typeof event.payload === 'string' && event.payload) {
        listener(event.payload);
      }
    });
  }

  async subscribeOpenSettings(listener: (tab: SettingsTab) => void) {
    return listen<unknown>('open-settings', (event) => {
      if (
        event.payload === 'manage' ||
        event.payload === 'server' ||
        event.payload === 'general'
      ) {
        listener(event.payload);
      }
    });
  }

  async subscribe(listener: (snapshot: DirectorySnapshot) => void) {
    return listen<unknown>('directory-changed', (event) => {
      const result = snapshotSchema.safeParse(event.payload);
      // An invalid event must never replace the last complete, valid snapshot.
      if (result.success) listener(result.data);
      else console.error('Invalid directory event', result.error);
    });
  }

  async openWindow(windowId: string) {
    const receipt = await invoke<string | null>('open_mapped_window', {
      windowId,
    });
    if (receipt) return this.presentedWindow(receipt);
  }

  async closeWindow(windowId: string) {
    await invoke('close_mapped_window', { windowId });
  }

  async selectDisplay(displayId: string, open: boolean) {
    const receipt = await invoke<string | null>('select_remote_display', {
      displayId,
      open,
    });
    if (receipt) return this.presentedWindow(receipt);
  }

  async controlMedia(sessionId: string, action: MediaAction) {
    await invoke('control_media', { sessionId, action });
  }

  async setProgress(windowId: string, progress: Progress) {
    await invoke('set_window_progress', { windowId, progress });
  }
}
