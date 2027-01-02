import type {
  AppSettings,
  AppSettingsUpdate,
  Artwork,
  AssetKind,
  DirectorySnapshot,
  InspectedCredential,
  LocalServerSnapshot,
  MediaAction,
  MicrophoneDevice,
  PairRemoteDraft,
  Progress,
  RemoteProfile,
  RemoteProfileDraft,
  RemoteLaunchTarget,
  RemoteSearchResults,
  ServerConfigDraft,
  SetupServiceDraft,
} from './model';

export type SettingsTab = 'manage' | 'server' | 'general';

export interface AppSettingsGateway {
  get(): Promise<AppSettings>;
  update(patch: AppSettingsUpdate): Promise<AppSettings>;
  listMicrophones?(): Promise<MicrophoneDevice[]>;
  subscribe?(listener: (settings: AppSettings) => void): Promise<() => void>;
  setShortcutRecording?(active: boolean): Promise<void>;
  subscribeShortcutRecord?(handlers: {
    onRecorded: (shortcut: string) => void;
    onCancelled: () => void;
    onInvalid: (reason: string) => void;
  }): Promise<() => void>;
}

export interface RemoteProfiles {
  list(): Promise<RemoteProfile[]>;
  save(draft: RemoteProfileDraft): Promise<RemoteProfile>;
  pair?(draft: PairRemoteDraft): Promise<RemoteProfile>;
  inspectIdentity?(path: string): Promise<InspectedCredential>;
  remove(id: string): Promise<void>;
  connect(id: string): Promise<void>;
  disconnect(id: string): Promise<void>;
  pickIdentity(): Promise<string | null>;
  switchViewMode?(
    id: string,
    mode: 'desktop' | 'window',
    targetId?: number,
  ): Promise<void>;
}

export type LocalServerSessionAction = 'returnControl' | 'restart';

export interface LocalServerGateway {
  snapshot(): Promise<LocalServerSnapshot>;
  saveConfig(draft: ServerConfigDraft): Promise<LocalServerSnapshot>;
  generatePairingCode(): Promise<LocalServerSnapshot>;
  clearPairingCode(): Promise<LocalServerSnapshot>;
  exportPairingBundle(deviceName: string): Promise<string | null>;
  revokeClient(clientId: string): Promise<LocalServerSnapshot>;
  disconnectClients(): Promise<LocalServerSnapshot>;
  controlSession(
    action: LocalServerSessionAction,
  ): Promise<LocalServerSnapshot>;
  setupService(draft: SetupServiceDraft): Promise<LocalServerSnapshot>;
  resetService?(): Promise<LocalServerSnapshot>;
  openPrivacySettings?(
    pane: 'screenCapture' | 'accessibility' | 'inputMonitoring' | 'microphone',
  ): Promise<void>;
  installVirtualHid?(): Promise<LocalServerSnapshot>;
  subscribeOpen?(listener: () => void): Promise<() => void>;
  subscribeChanged?(listener: () => void): Promise<() => void>;
}

export interface WindowAssets {
  read(windowId: string, kind: AssetKind): Promise<Artwork>;
  subscribe(
    listener: (windowId: string, kind: AssetKind) => void,
  ): Promise<() => void>;
}

export type ExchangeAction =
  'pushClipboard' | 'pullClipboard' | 'sendFiles' | 'sendFolders';
export interface ClipboardExchange {
  start(
    token: string,
    operation: string,
    action: ExchangeAction,
  ): Promise<boolean>;
  cancel(token: string, operation: string): Promise<void>;
}

/** A rendered mapping. The caller decides whether the user's opening interaction still owns focus. */
export interface OpenedWindow {
  focus(): Promise<void>;
}

/** Session data and intent boundary. Native handles and transport details stay in adapters. */
export interface ClientGateway {
  searchApplications?(
    scope: string,
    query: string,
  ): Promise<RemoteSearchResults>;
  launchApplication?(
    scope: string,
    target: RemoteLaunchTarget,
  ): Promise<OpenedWindow | void>;
  runRemoteCommand?(token: string): Promise<void>;
  readonly environment: 'desktop' | 'browser';
  readonly windowAssets?: WindowAssets;
  readonly remotes?: RemoteProfiles;
  readonly localServer?: LocalServerGateway;
  readonly settings?: AppSettingsGateway;
  readonly clipboard?: ClipboardExchange;
  setMicrophone?(token: string, enabled: boolean): Promise<void>;
  setSessionAudio?(backendId: string, enabled: boolean): Promise<void>;
  setSessionMicrophone?(backendId: string, enabled: boolean): Promise<void>;
  setTrayIconMapped?(iconId: string, mapped: boolean): Promise<void>;
  activateTrayIcon?(
    iconId: string,
    click: 'primary' | 'context',
  ): Promise<void>;
  snapshot(): Promise<DirectorySnapshot>;
  subscribe(
    listener: (snapshot: DirectorySnapshot) => void,
  ): Promise<() => void>;
  openWindow(windowId: string): Promise<OpenedWindow | void>;
  closeWindow(windowId: string): Promise<void>;
  selectDisplay(displayId: string, open: boolean): Promise<OpenedWindow | void>;
  controlMedia(sessionId: string, action: MediaAction): Promise<void>;
  setProgress(windowId: string, progress: Progress): Promise<void>;
  showLibrary(): Promise<void>;
  /** Switch the native entry window between transient search and regular pages. */
  setLauncherPage?(page: 'search' | 'remotes'): Promise<void>;
  /** True while AnyRemote's own remote UAC secure-desktop window owns local focus. */
  isUacPromptActive?(): Promise<boolean>;
  /** Dismiss the launcher without closing mappings or ending the session. */
  dismissLauncher(): Promise<void>;
  /** A native shortcut or entry point requested a fresh launcher interaction. */
  subscribeLauncherActivation(listener: () => void): Promise<() => void>;
  /** Native launcher window visibility changed (pauses background thumbnail polling when hidden). */
  subscribeLauncherVisibility?(
    listener: (visible: boolean) => void,
  ): Promise<() => void>;
  /** Current visibility of the native launcher window on mount. */
  isLauncherVisible?(): Promise<boolean>;
  /** Clicking a Remote's taskbar icon requested focusing that Remote's group. */
  subscribeFocusRemote?(
    listener: (backendId: string) => void,
  ): Promise<() => void>;
  /** Tray or shell requested opening the Settings view on a specific tab. */
  subscribeOpenSettings?(
    listener: (tab: SettingsTab) => void,
  ): Promise<() => void>;
}
