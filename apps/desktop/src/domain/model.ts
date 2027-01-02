import { z } from 'zod';

const id = z.string().regex(/^[a-z0-9-]+$/);
// Configured launcher IDs and tray icon tokens also allow uppercase letters, periods and underscores.
const launcherToken = z.string().regex(/^[A-Za-z0-9._-]+$/);
export const trayCatalogStateSchema = z.enum([
  'unsupported',
  'loading',
  'ready',
]);
export type TrayCatalogState = z.infer<typeof trayCatalogStateSchema>;
export const remoteTrayIconSchema = z.object({
  id: launcherToken,
  backendId: id,
  title: z.string(),
  appName: z.string().nullable().optional(),
  iconUrl: z.string().min(1).nullable().optional(),
  mapped: z.boolean(),
});
export type RemoteTrayIcon = z.infer<typeof remoteTrayIconSchema>;
const launchEntry = z.object({
  token: launcherToken,
  label: z.string(),
});
export const remoteSearchResultsSchema = z.object({
  applications: z.array(launchEntry).max(32),
  truncated: z.boolean(),
});
export type RemoteSearchResults = z.infer<typeof remoteSearchResultsSchema>;
export type RemoteLaunchTarget =
  { kind: 'launcher'; token: string } | { kind: 'path'; path: string };
export const remoteAppearanceSchema = z.object({
  color: z.string().default('cobalt'),
  icon: z.string().default('anyremote'),
  customIconPath: z.string().nullable().optional(),
});
export type RemoteAppearance = z.infer<typeof remoteAppearanceSchema>;

export const remoteAppearanceViewSchema = z.object({
  color: z.string().default('cobalt'),
  colorHex: z.string().default('#3B8CE2'),
  icon: z.string().default('anyremote'),
  customIconPath: z.string().nullable().optional(),
  iconUrl: z.string().nullable().optional(),
});
export type RemoteAppearanceView = z.infer<typeof remoteAppearanceViewSchema>;

export const remoteProfileSchema = z.object({
  id,
  name: z.string(),
  address: z.string(),
  identityPath: z.string(),
  autoConnect: z.boolean(),
  allowMicrophone: z.boolean().default(true),
  appearance: remoteAppearanceSchema.optional(),
});
export type RemoteProfile = z.infer<typeof remoteProfileSchema>;
export type RemoteProfileDraft = Omit<
  RemoteProfile,
  'id' | 'allowMicrophone'
> & { id?: string; allowMicrophone?: boolean };

export interface PairRemoteDraft {
  name?: string;
  pairingInput: string;
  pairingCode?: string;
  autoConnect: boolean;
  allowMicrophone?: boolean;
  appearance?: RemoteAppearance;
}

export const inspectedCredentialSchema = z.object({
  path: z.string(),
  isBundle: z.boolean(),
  suggestedName: z.string().nullable().optional(),
  suggestedAddress: z.string().nullable().optional(),
});
export type InspectedCredential = z.infer<typeof inspectedCredentialSchema>;

export const serverConfigSchema = z.object({
  enabled: z.boolean(),
  serverName: z.string(),
  listenAddress: z.string(),
  allowAppAudio: z.boolean(),
  allowMicrophone: z.boolean().default(true),
  allowClipboardExchange: z.boolean(),
  allowPasskey: z.boolean().default(true),
  exclusiveUser: z.string().nullable().optional(),
  exclusiveDomain: z.string().nullable().optional(),
  ownerSid: z.string().nullable().optional(),
  directMode: z.boolean().optional(),
});
export type ServerConfig = z.infer<typeof serverConfigSchema>;

export interface ServerConfigDraft {
  enabled: boolean;
  serverName: string;
  listenAddress: string;
  allowAppAudio: boolean;
  allowMicrophone: boolean;
  allowClipboardExchange: boolean;
  allowPasskey: boolean;
  exclusiveUser?: string | null;
  exclusiveDomain?: string | null;
  directMode?: boolean;
  autoStartUserLogin?: boolean;
}

export const activePairingViewSchema = z.object({
  code: z.string(),
  uri: z.string(),
  addresses: z.array(z.string()),
  expiresAtMs: z.number().nonnegative(),
});
export type ActivePairingView = z.infer<typeof activePairingViewSchema>;

export const authorizedClientViewSchema = z.object({
  id: z.string(),
  name: z.string(),
  fingerprint: z.string(),
  pairedAtMs: z.number().nonnegative(),
  lastConnectedAtMs: z.number().nonnegative().nullable().optional(),
  online: z.boolean(),
  remoteAddress: z.string().nullable().optional(),
});
export type AuthorizedClientView = z.infer<typeof authorizedClientViewSchema>;

export const exclusiveReadinessSchema = z.object({
  serviceInstalled: z.boolean(),
  serviceRunning: z.boolean(),
  credentialConfigured: z.boolean(),
  rdsServiceAvailable: z.boolean(),
  rdsAllowed: z.boolean(),
  ready: z.boolean(),
  hostBinaryFound: z.boolean().default(true),
  tipRegistered: z.boolean().default(true),
  serviceUpdateAvailable: z.boolean().default(false),
  serviceUpdateReasons: z.array(z.string()).default([]),
  installedHostVersion: z.string().nullable().optional().default(null),
  installedHostBuild: z.string().nullable().optional().default(null),
  bundledAppVersion: z.string().optional().default(''),
});
export type ExclusiveReadiness = z.infer<typeof exclusiveReadinessSchema>;

export const localServerStatusSchema = z.enum([
  'stopped',
  'starting',
  'running',
  'connected',
  'error',
]);
export type LocalServerStatus = z.infer<typeof localServerStatusSchema>;

export const macosVirtualHidSchema = z.object({
  driverInstalled: z.boolean(),
  brokerRunning: z.boolean(),
  pointingReady: z.boolean(),
});
export type MacosVirtualHidStatus = z.infer<typeof macosVirtualHidSchema>;

export const macosPermissionsSchema = z.object({
  screenCapture: z.boolean(),
  accessibility: z.boolean(),
  inputMonitoring: z.boolean(),
  virtualMicDevice: z.string().nullable().optional(),
});
export type MacosPermissionsStatus = z.infer<typeof macosPermissionsSchema>;

export const localServerSnapshotSchema = z.object({
  config: serverConfigSchema,
  defaultServerName: z.string().optional(),
  defaultListenAddress: z.string().optional(),
  sessionAccount: z.string().nullable().optional(),
  status: localServerStatusSchema,
  statusDetail: z.string(),
  autoStartUserLogin: z.boolean(),
  serverFingerprint: z.string(),
  candidateAddresses: z.array(z.string()),
  activeClientCount: z.number().int().nonnegative(),
  activePairing: activePairingViewSchema.nullable(),
  authorizedClients: z.array(authorizedClientViewSchema),
  exclusiveReadiness: exclusiveReadinessSchema,
  macosVirtualHid: macosVirtualHidSchema.optional(),
  macosPermissions: macosPermissionsSchema.optional(),
});
export type LocalServerSnapshot = z.infer<typeof localServerSnapshotSchema>;

export interface SetupServiceDraft {
  password?: string;
  exclusiveUser?: string;
  exclusiveDomain?: string;
  enableRds: boolean;
  autoEnable?: boolean;
}

export const languagePreferenceSchema = z.enum(['system', 'zh-CN', 'en']);
export type LanguagePreference = z.infer<typeof languagePreferenceSchema>;

export const effectiveLocaleSchema = z.enum(['zh-CN', 'en']);
export type EffectiveLocale = z.infer<typeof effectiveLocaleSchema>;

export const microphoneDeviceSchema = z.object({
  id: z.string(),
  name: z.string(),
  isDefault: z.boolean(),
});
export type MicrophoneDevice = z.infer<typeof microphoneDeviceSchema>;

export const appSettingsSchema = z.object({
  language: languagePreferenceSchema,
  effectiveLanguage: effectiveLocaleSchema,
  autostart: z.boolean(),
  launcherShortcut: z.string().nullable().optional().default('Win+R'),
  microphoneDeviceId: z.string().nullable().optional().default(null),
  buildId: z.string(),
});
export type AppSettings = z.infer<typeof appSettingsSchema>;

export interface AppSettingsUpdate {
  language?: LanguagePreference;
  autostart?: boolean;
  /** Pass `""` to disable the global shortcut, or a canonical chord like `"Alt+Space"`. */
  launcherShortcut?: string;
  /** Pass `""` to follow the system default device, or an explicit WASAPI endpoint ID. */
  microphoneDeviceId?: string;
}
export const progressSchema = z.object({
  state: z.enum(['normal', 'paused', 'error', 'indeterminate']),
  value: z.number().int().min(0).max(100),
});
export const backendCompatibilitySchema = z.object({
  state: z.enum(['compatible', 'hostOlder', 'clientOlder']),
  hostVersion: z.string().nullable().optional(),
  clientVersion: z.string(),
  hostBuild: z.string().nullable().optional(),
  protocolVersion: z.number().int().nonnegative(),
});
export type BackendCompatibility = z.infer<typeof backendCompatibilitySchema>;

export const sessionAudioSchema = z.object({
  supported: z.boolean(),
  allowed: z.boolean(),
});
export type SessionAudio = z.infer<typeof sessionAudioSchema>;

export const sessionMicrophoneSchema = z.object({
  supported: z.boolean(),
  allowed: z.boolean(),
  demanded: z.boolean(),
  capturing: z.boolean(),
  error: z.string().nullable().optional(),
});
export type SessionMicrophone = z.infer<typeof sessionMicrophoneSchema>;

const backendSchema = z.object({
  id,
  name: z.string(),
  hostname: z.string(),
  description: z.string(),
  status: z.enum(['connecting', 'online', 'restricted', 'offline']),
  latencyMs: z.number().nonnegative().nullable(),
  appearance: remoteAppearanceViewSchema.optional(),
  commands: z
    .object({
      launchers: z.array(launchEntry),
      launcherWindows: z.record(launcherToken, id).optional(),
      closeApps: z.record(id, id),
      launchScope: id.nullable().optional(),
      appSearch: z.boolean().optional(),
      launchByPath: z.boolean().optional(),
      returnControl: id.nullable(),
    })
    .default({ launchers: [], closeApps: {}, returnControl: null }),
  trayState: trayCatalogStateSchema.optional(),
  exchange: z.object({ targetId: id, token: id }).nullable().default(null),
  microphone: z
    .object({ targetId: id, token: id, enabled: z.boolean() })
    .nullable()
    .default(null),
  sessionAudio: sessionAudioSchema.nullable().optional(),
  sessionMicrophone: sessionMicrophoneSchema.nullable().optional(),
  compatibility: backendCompatibilitySchema.nullable().optional(),
});
const applicationSchema = z.object({
  id,
  backendId: id,
  name: z.string(),
  kind: z.enum([
    'generic',
    'editor',
    'browser',
    'terminal',
    'music',
    'files',
    'design',
  ]),
  iconUrl: z.string().min(1).nullable(),
  capabilities: z.object({
    media: z.boolean(),
    progress: z.boolean(),
  }),
});
const thumbnailSchema = z.object({
  url: z.string().min(1),
  width: z.number().int().positive(),
  height: z.number().int().positive(),
});
export const assetKindSchema = z.enum(['Icon', 'Thumbnail', 'TaskbarProgress']);
export type AssetKind = z.infer<typeof assetKindSchema>;
export const artworkSchema = z.discriminatedUnion('kind', [
  z.object({ kind: z.literal('image'), value: thumbnailSchema }),
  z.object({ kind: z.literal('progress'), value: progressSchema }),
  z.object({ kind: z.literal('unavailable') }),
]);
export type Artwork = z.infer<typeof artworkSchema>;
const windowSchema = z.object({
  id,
  applicationId: id,
  title: z.string(),
  subtitle: z.string(),
  opening: z.boolean().optional(),
  progress: progressSchema.nullable(),
  thumbnail: thumbnailSchema.nullable(),
});
const mediaSchema = z
  .object({
    id,
    applicationId: id,
    playing: z.boolean(),
    trackIndex: z.number().int().nonnegative(),
    tracks: z
      .array(
        z.object({
          title: z.string(),
          artist: z.string(),
          duration: z.string(),
        }),
      )
      .min(1),
  })
  .refine(
    (media) => media.trackIndex < media.tracks.length,
    'Invalid media track index',
  );
export const snapshotSchema = z.object({
  revision: z.number().int().nonnegative(),
  mode: z.enum(['demo', 'remote']),
  backends: z.array(backendSchema),
  applications: z.array(applicationSchema),
  windows: z.array(windowSchema),
  displays: z
    .array(
      z.object({
        id,
        backendId: id,
        name: z.string(),
        width: z.number().int().positive(),
        height: z.number().int().positive(),
        primary: z.boolean(),
        mapped: z.boolean(),
      }),
    )
    .default([]),
  trayIcons: z.array(remoteTrayIconSchema).optional(),
  mediaSessions: z.array(mediaSchema),
  mappings: z.array(z.object({ windowId: id })),
});

export type DirectorySnapshot = z.infer<typeof snapshotSchema>;
export type Backend = z.infer<typeof backendSchema>;
export type RemoteApplication = z.infer<typeof applicationSchema>;
export type RemoteWindow = z.infer<typeof windowSchema>;
export type WindowThumbnail = z.infer<typeof thumbnailSchema>;
export type MediaSession = z.infer<typeof mediaSchema>;
export type Progress = z.infer<typeof progressSchema>;
export type MediaAction = 'toggle' | 'previous' | 'next';

export interface WindowEntry {
  window: RemoteWindow;
  application: RemoteApplication;
  backend: Backend;
  media: MediaSession | undefined;
  mapped: boolean;
}

export function windowEntries(snapshot: DirectorySnapshot): WindowEntry[] {
  return snapshot.windows.flatMap((window) => {
    const application = snapshot.applications.find(
      (app) => app.id === window.applicationId,
    );
    const backend = snapshot.backends.find(
      (item) => item.id === application?.backendId,
    );
    if (!application || !backend) return [];
    return [
      {
        window,
        application,
        backend,
        media: snapshot.mediaSessions.find(
          (media) => media.applicationId === application.id,
        ),
        mapped: snapshot.mappings.some(
          (mapping) => mapping.windowId === window.id,
        ),
      },
    ];
  });
}
