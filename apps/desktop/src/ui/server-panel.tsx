import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronUp,
  Copy,
  Download,
  KeyRound,
  RefreshCw,
} from 'lucide-react';
import type { LocalServerGateway, SettingsTab } from '../domain/gateway';
import type { LocalServerSnapshot, ServerConfigDraft } from '../domain/model';
import { useI18n } from '../i18n/context';
import { errorMessage } from '../state/directory';
import { SettingsHeader } from './settings-tabs';

function toDraft(
  snapshot: LocalServerSnapshot,
  overrides: Partial<ServerConfigDraft> = {},
): ServerConfigDraft {
  return {
    enabled: snapshot.config.enabled,
    serverName: snapshot.config.serverName,
    listenAddress: snapshot.config.listenAddress,
    allowAppAudio: snapshot.config.allowAppAudio,
    allowMicrophone: snapshot.config.allowMicrophone,
    allowClipboardExchange: snapshot.config.allowClipboardExchange,
    allowPasskey: snapshot.config.allowPasskey,
    exclusiveUser: snapshot.config.exclusiveUser ?? undefined,
    exclusiveDomain: snapshot.config.exclusiveDomain ?? undefined,
    directMode: snapshot.config.directMode ?? false,
    autoStartUserLogin: snapshot.autoStartUserLogin,
    ...overrides,
  };
}

export function ServerPanel({
  localServer,
  showRemotes = false,
  onSelectTab,
  onServiceUpdateChange,
  close,
}: {
  localServer: LocalServerGateway;
  showRemotes?: boolean;
  onSelectTab: (tab: SettingsTab) => void;
  onServiceUpdateChange?: (available: boolean) => void;
  close: () => void;
}) {
  const { t } = useI18n();
  const id = useId();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const tabRef = useRef<HTMLButtonElement>(null);
  const passwordInputRef = useRef<HTMLInputElement>(null);
  const liveRef = useRef(false);
  const busyRef = useRef(false);

  const [snapshot, setSnapshot] = useState<LocalServerSnapshot | null>(null);
  const [serverName, setServerName] = useState('');
  const [listenAddress, setListenAddress] = useState('');
  const [password, setPassword] = useState('');
  const [working, setWorking] = useState(false);
  const [editingService, setEditingService] = useState(false);
  const [confirmingReset, setConfirmingReset] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [serviceFeedback, setServiceFeedback] = useState<{
    kind: 'ok' | 'error';
    text: string;
  } | null>(null);

  function applySnapshot(next: LocalServerSnapshot, syncFields = false) {
    setSnapshot(next);
    if (syncFields) {
      setServerName(next.config.serverName);
      setListenAddress(next.config.listenAddress);
    }
  }

  useEffect(() => {
    if (!snapshot) return;
    onServiceUpdateChange?.(
      Boolean(snapshot.exclusiveReadiness.serviceUpdateAvailable),
    );
  }, [snapshot, onServiceUpdateChange]);

  useLayoutEffect(() => {
    liveRef.current = true;
    (tabRef.current ?? headingRef.current)?.focus({ preventScroll: true });
    void localServer
      .snapshot()
      .then((initial) => {
        if (liveRef.current) applySnapshot(initial, true);
      })
      .catch((cause: unknown) => {
        if (liveRef.current) setError(errorMessage(cause));
      });

    return () => {
      liveRef.current = false;
    };
  }, [localServer]);

  useEffect(() => {
    let disposed = false;
    let stopWatcher: (() => void) | undefined;

    const reload = () => {
      void localServer
        .snapshot()
        .then((latest) => {
          if (!disposed && liveRef.current) applySnapshot(latest, false);
        })
        .catch(() => {});
    };

    if (localServer.subscribeChanged) {
      void localServer
        .subscribeChanged(reload)
        .then((stop) => {
          if (disposed) stop();
          else stopWatcher = stop;
        })
        .catch(() => {});
    }

    window.addEventListener('focus', reload);

    return () => {
      disposed = true;
      stopWatcher?.();
      window.removeEventListener('focus', reload);
    };
  }, [localServer]);

  async function runOp(
    task: () => Promise<LocalServerSnapshot | void>,
    message = '',
    syncFields = false,
  ) {
    if (busyRef.current) return;
    busyRef.current = true;
    setWorking(true);
    setError('');
    if (message) setNotice('');
    try {
      const next = await task();
      if (liveRef.current) {
        if (next) applySnapshot(next, syncFields);
        if (message) setNotice(message);
      }
    } catch (cause) {
      if (liveRef.current) setError(errorMessage(cause));
    } finally {
      busyRef.current = false;
      if (liveRef.current) setWorking(false);
    }
  }

  async function copyText(value: string, label: string) {
    try {
      await navigator.clipboard.writeText(value);
      if (liveRef.current) setNotice(t.server.copied(label));
    } catch {
      if (liveRef.current) setError(t.server.copyFailed(label));
    }
  }

  function updateConfig(overrides: Partial<ServerConfigDraft>) {
    if (!snapshot) return;
    void runOp(() => localServer.saveConfig(toDraft(snapshot, overrides)));
  }

  function saveEndpoint() {
    if (!snapshot) return;
    void runOp(async () => {
      const next = await localServer.saveConfig(
        toDraft(snapshot, {
          serverName: serverName.trim(),
          listenAddress: listenAddress.trim(),
        }),
      );
      if (liveRef.current) {
        setServerName(next.config.serverName);
        setListenAddress(next.config.listenAddress);
      }
      return next;
    });
  }

  const endpointDirty =
    !!snapshot &&
    (serverName.trim() !== snapshot.config.serverName ||
      listenAddress.trim() !== snapshot.config.listenAddress);

  const isMacOsHost =
    snapshot?.exclusiveReadiness.installedHostBuild === 'macos-host';
  const isDirectMode = Boolean(snapshot?.config.directMode);
  const needsExclusiveSetup =
    !!snapshot &&
    !snapshot.exclusiveReadiness.ready &&
    !isMacOsHost &&
    !isDirectMode;
  const needsMacPermissions =
    !!snapshot && isMacOsHost && !snapshot.exclusiveReadiness.ready;
  useEffect(() => {
    if (!isMacOsHost) return;
    const onFocus = () => {
      void localServer
        .snapshot()
        .then((next) => {
          if (liveRef.current) applySnapshot(next, false);
        })
        .catch(() => {});
    };
    window.addEventListener('focus', onFocus);
    return () => window.removeEventListener('focus', onFocus);
  }, [isMacOsHost, localServer]);

  const showServiceForm = needsExclusiveSetup || editingService;
  const heroDetail = snapshot ? t.server.statusDetail(snapshot) : '';
  const accountDisplay =
    snapshot?.sessionAccount ||
    (snapshot?.config.exclusiveUser
      ? `${snapshot.config.exclusiveDomain && snapshot.config.exclusiveDomain !== '.' ? `${snapshot.config.exclusiveDomain}\\` : ''}${snapshot.config.exclusiveUser}`
      : '');

  return (
    <main
      className="launcher launcher-page-transition"
      aria-label={t.server.pageAria}
      onKeyDown={(e) => {
        if (
          e.key === 'Escape' &&
          !e.nativeEvent.isComposing &&
          e.keyCode !== 229 &&
          !working
        ) {
          e.preventDefault();
          close();
        }
      }}
    >
      <SettingsHeader
        activeTab="server"
        showRemotes={showRemotes}
        showServer={true}
        serverBadge={Boolean(
          snapshot?.exclusiveReadiness.serviceUpdateAvailable,
        )}
        disabled={working}
        headingRef={headingRef}
        activeTabRef={tabRef}
        onSelectTab={onSelectTab}
        onClose={close}
        trailing={
          <button
            type="button"
            className="launcher-clear"
            aria-label={t.server.refreshAria}
            title={t.server.refreshTitle}
            disabled={working}
            onClick={() => void runOp(() => localServer.snapshot(), '', true)}
          >
            <RefreshCw aria-hidden="true" />
          </button>
        }
      />

      <div className="remote-page-body">
        <div className="server-panel-stack">
          {error && (
            <p role="alert" className="server-banner server-banner-error">
              {error}
            </p>
          )}
          {notice && !error && (
            <p role="status" className="server-banner">
              {notice}
            </p>
          )}
          {snapshot?.exclusiveReadiness.serviceUpdateAvailable && (
            <div role="status" className="server-banner server-banner-update">
              <div className="server-update-copy">
                <div className="server-update-title">
                  {t.server.updateBannerTitle}
                </div>
                <p className="server-update-body">
                  {t.server.updateBannerBody(
                    snapshot.exclusiveReadiness.serviceUpdateReasons ?? [],
                  )}
                </p>
              </div>
              <button
                type="button"
                className="launcher-footer-button launcher-primary"
                disabled={working}
                onClick={() =>
                  void runOp(
                    () => localServer.setupService({ enableRds: true }),
                    t.server.updateBannerDone,
                    true,
                  )
                }
              >
                {t.server.updateBannerAction}
              </button>
            </div>
          )}
          {snapshot &&
            snapshot.exclusiveReadiness.hostBinaryFound === false &&
            !snapshot.exclusiveReadiness.serviceInstalled && (
              <p role="alert" className="server-banner server-banner-error">
                {t.server.hostBinaryMissingWarning}
              </p>
            )}

          {(needsMacPermissions ||
            (snapshot?.macosPermissions &&
              !snapshot.macosPermissions.inputMonitoring)) &&
            localServer.openPrivacySettings && (
              <div role="status" className="server-banner">
                <span>
                  {needsMacPermissions
                    ? snapshot.statusDetail
                    : '未授予「输入监控」权限：整桌面模式下的 Cmd+Tab / Spotlight 系统快捷键拦截需要开启此权限。'}
                </span>
                <div className="server-hero-actions">
                  {(!snapshot?.macosPermissions ||
                    !snapshot.macosPermissions.screenCapture) && (
                    <button
                      type="button"
                      className="launcher-footer-button launcher-primary"
                      disabled={working}
                      onClick={() =>
                        void localServer.openPrivacySettings?.('screenCapture')
                      }
                    >
                      屏幕录制权限
                    </button>
                  )}
                  {(!snapshot?.macosPermissions ||
                    !snapshot.macosPermissions.accessibility) && (
                    <button
                      type="button"
                      className="launcher-footer-button"
                      disabled={working}
                      onClick={() =>
                        void localServer.openPrivacySettings?.('accessibility')
                      }
                    >
                      辅助功能权限
                    </button>
                  )}
                  {snapshot?.macosPermissions &&
                    !snapshot.macosPermissions.inputMonitoring && (
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void localServer.openPrivacySettings?.(
                            'inputMonitoring',
                          )
                        }
                      >
                        输入监控权限
                      </button>
                    )}
                  <button
                    type="button"
                    className="launcher-footer-button"
                    disabled={working}
                    onClick={() =>
                      void localServer.openPrivacySettings?.('microphone')
                    }
                  >
                    麦克风权限
                  </button>
                </div>
              </div>
            )}

          {snapshot?.macosVirtualHid &&
            !snapshot.macosVirtualHid.pointingReady &&
            localServer.installVirtualHid && (
              <div role="status" className="server-banner">
                <span>
                  {snapshot.macosVirtualHid.driverInstalled &&
                  snapshot.macosVirtualHid.brokerRunning
                    ? '虚拟 HID 驱动已安装，请在 macOS「系统设置 → 通用 → 登录项与扩展」中允许 Karabiner DriverKit 扩展后刷新。'
                    : '启用虚拟 HID 驱动后，远端桌面可原生点击 macOS Dock、顶部菜单栏与控制中心。'}
                </span>
                <div className="server-hero-actions">
                  <button
                    type="button"
                    className="launcher-footer-button launcher-primary"
                    disabled={working}
                    onClick={() =>
                      void runOp(
                        () => localServer.installVirtualHid!(),
                        '虚拟 HID 驱动安装命令已执行，如弹出系统扩展提示请在系统设置中允许。',
                        true,
                      )
                    }
                  >
                    {snapshot.macosVirtualHid.driverInstalled
                      ? '重新激活虚拟 HID'
                      : '一键启用虚拟 HID 驱动'}
                  </button>
                </div>
              </div>
            )}

          {snapshot && (
            <>
              <section
                className="server-card server-hero"
                aria-label={t.server.heroAria}
              >
                <div className="server-hero-main">
                  <div className="server-hero-title-row">
                    <span className="server-hero-title">
                      {t.server.heroTitle}
                    </span>
                    <span
                      className="server-status-pill"
                      data-status={snapshot.status}
                    >
                      {t.server.status[snapshot.status]}
                    </span>
                  </div>
                  {heroDetail && (
                    <p className="server-hero-detail">{heroDetail}</p>
                  )}
                  {snapshot.candidateAddresses.length > 0 && (
                    <p className="server-hero-endpoints">
                      {t.server.localAddresses(
                        snapshot.candidateAddresses.join(' · '),
                      )}
                    </p>
                  )}
                </div>

                <div className="server-hero-actions">
                  {snapshot.status === 'error' &&
                    snapshot.config.enabled &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button launcher-primary"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('restart'),
                            t.server.retryStartDone,
                          )
                        }
                      >
                        {t.server.retryStart}
                      </button>
                    )}
                  {snapshot.config.enabled &&
                    snapshot.status === 'connected' &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('returnControl'),
                            t.server.returnControlDone,
                          )
                        }
                      >
                        {t.server.returnControl}
                      </button>
                    )}
                  {snapshot.activeClientCount > 0 && (
                    <button
                      type="button"
                      className="launcher-footer-button"
                      disabled={working}
                      onClick={() =>
                        void runOp(
                          () => localServer.disconnectClients(),
                          t.server.disconnectAllDone,
                        )
                      }
                    >
                      {t.server.disconnectAll}
                    </button>
                  )}
                  <button
                    type="button"
                    className={
                      snapshot.config.enabled || needsExclusiveSetup
                        ? 'launcher-footer-button'
                        : 'launcher-footer-button launcher-primary'
                    }
                    disabled={working}
                    onClick={() => {
                      if (!snapshot.config.enabled && needsExclusiveSetup) {
                        setEditingService(true);
                        passwordInputRef.current?.focus();
                        return;
                      }
                      updateConfig({ enabled: !snapshot.config.enabled });
                    }}
                  >
                    {snapshot.config.enabled
                      ? t.server.stopServer
                      : t.server.startServer}
                  </button>
                </div>
              </section>

              {!isMacOsHost && (
                <section
                  className="server-section"
                  aria-labelledby={`${id}-mode`}
                >
                  <div className="server-section-header">
                    <h2 id={`${id}-mode`} className="server-section-title">
                      {isDirectMode
                        ? '直连当前桌面模式（无需 Windows 密码）'
                        : t.server.sectionExclusiveTitle}
                    </h2>
                    <div className="server-hero-actions">
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          updateConfig({ directMode: !isDirectMode })
                        }
                      >
                        {isDirectMode
                          ? '切换到独占虚拟屏模式'
                          : '切换到无密码直连模式'}
                      </button>
                      {!isDirectMode && !needsExclusiveSetup && (
                        <button
                          type="button"
                          className="server-collapse-toggle"
                          aria-expanded={showServiceForm}
                          onClick={() => {
                            setConfirmingReset(false);
                            setEditingService((open) => !open);
                          }}
                        >
                          {showServiceForm
                            ? t.server.hideServiceSetup
                            : t.server.editServiceSetup}
                          {showServiceForm ? (
                            <ChevronUp aria-hidden="true" />
                          ) : (
                            <ChevronDown aria-hidden="true" />
                          )}
                        </button>
                      )}
                    </div>
                  </div>
                  {isDirectMode ? (
                    <div className="server-card server-service-card">
                      <p className="server-hero-detail">
                        直接共享当前已登录的 Windows 交互桌面，无需设置 Windows
                        账户密码或安装独占系统服务；关闭 AnyRemote
                        客户端后被控服务会随之停止。
                      </p>
                    </div>
                  ) : (
                    <div className="server-card server-service-card">
                      <div className="server-readiness-grid">
                        <div className="server-readiness-item">
                          <span>{t.server.readinessService}</span>
                          <span
                            data-ready={
                              snapshot.exclusiveReadiness.serviceRunning
                            }
                          >
                            {snapshot.exclusiveReadiness.serviceRunning
                              ? t.server.readinessServiceRunning
                              : snapshot.exclusiveReadiness.serviceInstalled
                                ? t.server.readinessServiceInstalled
                                : t.server.readinessServicePending}
                          </span>
                        </div>
                        <div className="server-readiness-item">
                          <span>{t.server.readinessCred}</span>
                          <span
                            data-ready={
                              snapshot.exclusiveReadiness.credentialConfigured
                            }
                          >
                            {snapshot.exclusiveReadiness.credentialConfigured
                              ? t.server.readinessCredReady
                              : t.server.readinessCredPending}
                          </span>
                        </div>
                        <div className="server-readiness-item">
                          <span>{t.server.readinessRds}</span>
                          <span
                            data-ready={
                              snapshot.exclusiveReadiness.rdsServiceAvailable &&
                              snapshot.exclusiveReadiness.rdsAllowed
                            }
                          >
                            {!snapshot.exclusiveReadiness.rdsServiceAvailable
                              ? t.server.readinessRdsUnsupported
                              : snapshot.exclusiveReadiness.rdsAllowed
                                ? t.server.readinessRdsReady
                                : t.server.readinessRdsAutoEnable}
                          </span>
                        </div>
                      </div>

                      {showServiceForm && (
                        <div className="server-inline-fields server-service-form">
                          {accountDisplay && (
                            <div className="remote-field">
                              <span className="remote-field-label">
                                {t.server.accountLabel}
                              </span>
                              <span className="server-account-value">
                                {accountDisplay}
                              </span>
                            </div>
                          )}
                          <div className="remote-field">
                            <label htmlFor={`${id}-exc-pass`}>
                              {t.server.passwordLabel}
                            </label>
                            <input
                              ref={passwordInputRef}
                              id={`${id}-exc-pass`}
                              type="password"
                              value={password}
                              onChange={(e) => {
                                setPassword(e.target.value);
                                setServiceFeedback(null);
                              }}
                              placeholder={
                                snapshot.exclusiveReadiness.credentialConfigured
                                  ? t.server.passwordConfiguredPlaceholder
                                  : t.server.passwordInitialPlaceholder
                              }
                              autoComplete="current-password"
                            />
                          </div>
                          {serviceFeedback && (
                            <p
                              role={
                                serviceFeedback.kind === 'error'
                                  ? 'alert'
                                  : 'status'
                              }
                              className={
                                serviceFeedback.kind === 'error'
                                  ? 'server-inline-feedback server-inline-feedback-error'
                                  : 'server-inline-feedback'
                              }
                            >
                              {serviceFeedback.text}
                            </p>
                          )}
                          {confirmingReset ? (
                            <div className="server-service-footer">
                              <span className="server-reset-note">
                                {t.server.resetConfirmText}
                              </span>
                              <div className="server-service-actions">
                                <button
                                  type="button"
                                  className="launcher-footer-button"
                                  disabled={working}
                                  onClick={() => setConfirmingReset(false)}
                                >
                                  {t.server.resetCancelAction}
                                </button>
                                <button
                                  type="button"
                                  className="launcher-footer-button remote-delete"
                                  disabled={working}
                                  onClick={() => {
                                    const reset = localServer.resetService;
                                    if (!reset || busyRef.current) return;
                                    busyRef.current = true;
                                    setWorking(true);
                                    setError('');
                                    setNotice('');
                                    setServiceFeedback(null);
                                    void (async () => {
                                      try {
                                        const next = await reset();
                                        if (!liveRef.current) return;
                                        setPassword('');
                                        setConfirmingReset(false);
                                        applySnapshot(next, true);
                                        setServiceFeedback({
                                          kind: 'ok',
                                          text: t.server.resetDone,
                                        });
                                      } catch (cause: unknown) {
                                        if (liveRef.current) {
                                          setServiceFeedback({
                                            kind: 'error',
                                            text: errorMessage(cause),
                                          });
                                        }
                                      } finally {
                                        busyRef.current = false;
                                        if (liveRef.current) setWorking(false);
                                      }
                                    })();
                                  }}
                                >
                                  {t.server.resetConfirmAction}
                                </button>
                              </div>
                            </div>
                          ) : (
                            <div className="server-service-footer">
                              <p className="server-service-sub">
                                {t.server.serviceHeaderSub}
                              </p>
                              <div className="server-service-actions">
                                {localServer.resetService &&
                                  (snapshot.exclusiveReadiness
                                    .serviceInstalled ||
                                    snapshot.exclusiveReadiness
                                      .credentialConfigured) && (
                                    <button
                                      type="button"
                                      className="launcher-footer-button remote-delete"
                                      disabled={working}
                                      onClick={() => {
                                        setServiceFeedback(null);
                                        setConfirmingReset(true);
                                      }}
                                    >
                                      {t.server.resetButton}
                                    </button>
                                  )}
                                <button
                                  type="button"
                                  className={
                                    needsExclusiveSetup
                                      ? 'launcher-footer-button launcher-primary'
                                      : 'launcher-footer-button'
                                  }
                                  disabled={working}
                                  onClick={() => {
                                    if (
                                      !snapshot.exclusiveReadiness
                                        .credentialConfigured &&
                                      !password
                                    ) {
                                      setServiceFeedback({
                                        kind: 'error',
                                        text: t.server.setupPasswordMissing,
                                      });
                                      return;
                                    }
                                    if (busyRef.current) return;
                                    busyRef.current = true;
                                    setWorking(true);
                                    setError('');
                                    setNotice('');
                                    setServiceFeedback(null);
                                    void (async () => {
                                      try {
                                        const next =
                                          await localServer.setupService({
                                            password: password || undefined,
                                            enableRds: true,
                                            autoEnable: needsExclusiveSetup,
                                          });
                                        if (!liveRef.current) return;
                                        setPassword('');
                                        applySnapshot(next, true);
                                        if (next.exclusiveReadiness.ready) {
                                          setEditingService(false);
                                        }
                                        setServiceFeedback({
                                          kind: 'ok',
                                          text: t.server.setupSuccess,
                                        });
                                      } catch (cause: unknown) {
                                        if (liveRef.current) {
                                          setServiceFeedback({
                                            kind: 'error',
                                            text: errorMessage(cause),
                                          });
                                        }
                                      } finally {
                                        busyRef.current = false;
                                        if (liveRef.current) setWorking(false);
                                      }
                                    })();
                                  }}
                                >
                                  {snapshot.exclusiveReadiness.ready
                                    ? t.server.setupUpdateButton
                                    : t.server.setupEnableButton}
                                </button>
                              </div>
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  )}
                </section>
              )}

              <section
                className="server-section"
                aria-labelledby={`${id}-pair`}
              >
                <h2 id={`${id}-pair`} className="server-section-title">
                  {t.server.pairSectionTitle}
                </h2>
                <div className="server-card server-pair-box">
                  <div className="server-pair-bar">
                    <p className="server-service-sub">
                      {t.server.pairCardHint}
                    </p>
                    <div className="server-section-actions">
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.generatePairingCode(),
                            t.server.generateCodeDone,
                          )
                        }
                      >
                        <KeyRound aria-hidden="true" />
                        {t.server.generateCode}
                      </button>
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(async () => {
                            const savedPath =
                              await localServer.exportPairingBundle(
                                t.server.exportDefaultDeviceName,
                              );
                            if (savedPath && liveRef.current) {
                              setNotice(t.server.exportBundleDone(savedPath));
                            }
                            return localServer.snapshot();
                          })
                        }
                      >
                        <Download aria-hidden="true" />
                        {t.server.exportBundle}
                      </button>
                    </div>
                  </div>

                  {snapshot.activePairing && (
                    <div className="server-pairing-active">
                      <div className="server-pairing-top">
                        <div>
                          <div className="server-pairing-label">
                            {t.server.pairingCodeHeading}
                          </div>
                          <div
                            className="server-pairing-code"
                            aria-label={t.server.pairingCodeAria}
                          >
                            {snapshot.activePairing.code}
                          </div>
                        </div>
                        <div className="server-pairing-buttons">
                          <button
                            type="button"
                            className="launcher-footer-button"
                            onClick={() =>
                              void copyText(
                                snapshot.activePairing!.code,
                                t.server.copyCodeLabel,
                              )
                            }
                          >
                            <Copy aria-hidden="true" />
                            {t.server.copyCode}
                          </button>
                          <button
                            type="button"
                            className="launcher-footer-button launcher-primary"
                            onClick={() =>
                              void copyText(
                                snapshot.activePairing!.uri,
                                t.server.copyLinkLabel,
                              )
                            }
                          >
                            <Copy aria-hidden="true" />
                            {t.server.copyLink}
                          </button>
                          <button
                            type="button"
                            className="launcher-footer-button"
                            disabled={working}
                            onClick={() =>
                              void runOp(
                                () => localServer.clearPairingCode(),
                                t.server.closeCodeDone,
                              )
                            }
                          >
                            {t.server.closeCode}
                          </button>
                        </div>
                      </div>
                      <div className="server-pairing-meta">
                        {t.server.pairingHintBeforeAddr}
                        <code>{snapshot.activePairing.addresses[0]}</code>
                        {t.server.pairingHintAfterAddr}
                        {!snapshot.config.enabled &&
                          t.server.pairingHintEnableNote}
                      </div>
                    </div>
                  )}
                </div>
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-clients`}
              >
                <h2 id={`${id}-clients`} className="server-section-title">
                  {t.server.clientsSectionTitle(
                    snapshot.authorizedClients.length,
                  )}
                </h2>
                {snapshot.authorizedClients.length === 0 ? (
                  <p className="server-empty-note">{t.server.clientsEmpty}</p>
                ) : (
                  <ul
                    className="server-client-list"
                    aria-label={t.server.clientsListAria}
                  >
                    {snapshot.authorizedClients.map((client) => (
                      <li key={client.id} className="server-client-row">
                        <div className="remote-profile-text">
                          <span className="remote-profile-name">
                            {client.name}
                          </span>
                          <span className="remote-profile-detail">
                            {t.server.fingerprintPrefix(
                              client.fingerprint.slice(0, 16),
                            )}
                            {client.remoteAddress
                              ? ` · ${client.remoteAddress}`
                              : ''}
                          </span>
                        </div>
                        <span
                          className="server-client-status"
                          data-online={client.online}
                        >
                          {client.online
                            ? t.server.clientOnline
                            : t.server.clientOffline}
                        </span>
                        <button
                          type="button"
                          className="launcher-footer-button remote-delete"
                          disabled={working}
                          aria-label={t.server.revokeAria(client.name)}
                          onClick={() =>
                            void runOp(
                              () => localServer.revokeClient(client.id),
                              t.server.revokeDone(client.name),
                            )
                          }
                        >
                          {t.server.revoke}
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-settings`}
              >
                <h2 id={`${id}-settings`} className="server-section-title">
                  {t.server.settingsSectionTitle}
                </h2>
                <div className="server-card server-settings-card">
                  <div className="server-inline-fields">
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-name`}>
                        {t.server.serverNameLabel}
                      </label>
                      <input
                        id={`${id}-srv-name`}
                        value={serverName}
                        onChange={(e) => setServerName(e.target.value)}
                        placeholder={
                          snapshot.defaultServerName ||
                          t.server.serverNamePlaceholder
                        }
                        autoComplete="off"
                      />
                    </div>
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-listen`}>
                        {t.server.listenAddressLabel}
                      </label>
                      <input
                        id={`${id}-srv-listen`}
                        value={listenAddress}
                        onChange={(e) => setListenAddress(e.target.value)}
                        placeholder={
                          snapshot.defaultListenAddress || '0.0.0.0:24946'
                        }
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </div>
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-autostart`}>
                        登录时自动启动
                      </label>
                      <div className="server-service-actions">
                        <button
                          id={`${id}-srv-autostart`}
                          type="button"
                          role="switch"
                          aria-checked={snapshot.autoStartUserLogin}
                          className={
                            snapshot.autoStartUserLogin
                              ? 'launcher-footer-button launcher-primary'
                              : 'launcher-footer-button'
                          }
                          disabled={working}
                          onClick={() =>
                            void runOp(
                              () =>
                                localServer.saveConfig(
                                  toDraft(snapshot, {
                                    autoStartUserLogin:
                                      !snapshot.autoStartUserLogin,
                                  }),
                                ),
                              snapshot.autoStartUserLogin
                                ? '已关闭登录时自动启动。'
                                : '已开启登录时自动启动。',
                            )
                          }
                        >
                          {snapshot.autoStartUserLogin ? '已开启' : '未开启'}
                        </button>
                      </div>
                    </div>
                    {endpointDirty && (
                      <div className="server-service-actions">
                        <button
                          type="button"
                          className="launcher-footer-button launcher-primary"
                          disabled={working}
                          onClick={saveEndpoint}
                        >
                          {t.server.saveEndpointButton}
                        </button>
                      </div>
                    )}
                  </div>
                </div>
              </section>
            </>
          )}
        </div>
      </div>
    </main>
  );
}
