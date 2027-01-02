import type {
  EffectiveLocale,
  LocalServerSnapshot,
  LocalServerStatus,
} from '../domain/model';

const zhCN = {
  app: {
    errorBoundaryTitle: '界面遇到了一点问题',
    errorBoundaryBody: '重新加载工作台后再试一次。',
    reload: '重新加载',
    windowUnavailable: '窗口已不可用',
    backToList: '返回窗口列表',
    openAnyRemote: '打开 AnyRemote',
    bootErrorTitle: '工作区暂时无法打开',
    bootLoadingTitle: '正在读取窗口',
    retry: '重试',
    closeNotice: '关闭提示',
  },
  launcher: {
    ariaLabel: 'AnyRemote 窗口启动器',
    searchPlaceholder: '搜索窗口或应用…',
    searchAriaLabel: '搜索窗口或应用',
    clearSearch: '清除搜索',
    settingsButton: '设置',
    settingsTooltip: (modifier: string) => `设置 (${modifier}+,)`,
    settingsUpdateTooltip: (modifier: string) =>
      `设置 (${modifier}+,) · 本机被控服务有可用更新`,
    chooseLaunchRemoteHeading: '选择启动远端',
    chooseLaunchRemoteAria: '启动远端',
    remoteMenuAria: (label: string) => `${label}的远端菜单`,
    desktopOpenQuickAria: (label: string) => `打开 ${label} 的完整桌面`,
    desktopFocusQuickAria: (label: string) => `聚焦 ${label} 的完整桌面`,
    speakerQuickAria: (label: string, enabled: boolean) =>
      enabled ? `关闭 ${label} 远端音频` : `开启 ${label} 远端音频`,
    speakerOnTooltip: '远端音频：已开启（点击静音）',
    speakerOffTooltip: '远端音频：已静音（点击开启）',
    micQuickAria: (label: string, enabled: boolean, live: boolean) =>
      enabled
        ? live
          ? `关闭 ${label} 麦克风转发（录音中）`
          : `关闭 ${label} 麦克风转发`
        : `开启 ${label} 麦克风转发`,
    micLiveTooltip: '转发麦克风：录音中（点击关闭）',
    micOnTooltip: '转发麦克风：已开启（按需采集，点击关闭）',
    micOffTooltip: '转发麦克风：已关闭（点击开启）',
    statusOffline: '离线',
    statusConnecting: '正在连接',
    statusRestricted: '受限',
    statusMapped: '已映射',
    statusMapping: '正在建立映射…',
    statusLaunching: '正在启动…',
    micLiveBadge: '录音中',
    progressAria: '远端任务进度',
    primaryLaunchApp: '启动应用',
    primaryFocusDesktop: '聚焦桌面',
    primaryOpenDesktop: '打开桌面',
    primaryFocusWindow: '聚焦窗口',
    primaryMapWindow: '映射窗口',
    primaryConnect: '连接',
    primaryConnecting: '正在连接…',
    connectAction: '连接',
    connectRemoteAria: (label: string) => `连接 ${label}`,
    primaryMappingPending: '正在映射…',
    primaryOpeningDesktopPending: '正在打开桌面…',
    rowAria: (
      title: string,
      subtitle: string,
      mapped: boolean,
      primary: string,
    ) => `${title}，${subtitle}，${mapped ? '已映射，' : ''}${primary}`,
    emptyNoPathAllowed: '已连接的远端均未允许按路径启动',
    emptyNeedFullExePath: '请输入远端本地磁盘上 .exe 文件的完整路径',
    emptyConnecting: '正在连接远端…',
    emptyOffline: '远端当前离线',
    emptyNoRemotes: '尚未连接远端',
    emptySearching: '正在搜索应用…',
    emptySearchIncomplete: '应用搜索未完成',
    emptyNoResults: '没有找到窗口或应用',
    emptyNoWindows: '暂无可用窗口',
    addRemote: '添加远端',
    searchFailedSuffix: '的应用搜索失败',
    searchJoinSep: '、',
    searchTruncatedHint: '继续输入可缩小搜索范围',
    panelActionsAria: '窗口操作',
    backToRemoteMenu: '返回远端菜单',
    backToPreview: '返回预览',
    backToList: '返回列表',
    actionsGroupAria: '操作',
    actionsButton: '操作',
    switchingMic: '正在切换麦克风…',
    transferring: '正在传输…',
    clipboardPulled: '已更新本机剪贴板',
    clipboardPushed: '已发送到远端剪贴板',
    previewHeading: '窗口预览',
    previewDemo: '示例',
    pickRemoteHint: '选择远端',
    srActionsCount: (n: number) => `${n} 个操作`,
    srResultsCount: (n: number) => `${n} 项结果`,
    actionGroupMapping: '映射',
    actionUnmap: '取消映射',
    actionExitDesktop: '退出桌面',
    actionGroupClipboard: '剪贴板',
    actionCancelTransfer: '取消传输',
    actionPushClipboard: '发送本机剪贴板',
    actionPullClipboard: '取回远端剪贴板',
    actionSendFiles: '发送文件到远端剪贴板…',
    actionSendFolders: '发送文件夹到远端剪贴板…',
    actionGroupAudio: '音频',
    actionMicOff: '关闭本机麦克风',
    actionMicOn: '开启本机麦克风',
    actionGroupRemoteApp: '远端应用',
    actionCloseApp: '请求关闭远端应用',
  },
  items: {
    primaryDisplay: '主显示器',
    display: '显示器',
    windowOrdinal: (ordinal: number, appName: string) =>
      `窗口 ${ordinal} · ${appName}`,
    launchRemoteApp: '启动远端应用',
    launchExecutable: (exe: string) => `启动 ${exe}`,
  },
  thumbnail: {
    alt: (title: string) => `${title}的缩略图`,
    empty: '暂无窗口预览',
    unavailable: '预览暂不可用',
    loading: '正在加载预览…',
  },
  remoteMenu: {
    backToList: '返回列表',
    focusDesktop: '聚焦桌面',
    openDesktop: '打开桌面',
    focusingDesktop: '正在聚焦桌面…',
    openingDesktop: '正在打开桌面…',
    displayFallback: (index: number) => `显示器 ${index}`,
    displayDuplicate: (name: string, index: number) => `${name}（${index}）`,
    primaryPrefix: '主显示器 · ',
    desktopActions: '桌面操作',
    desktopActionsFor: (identity: string) => `${identity}的桌面操作`,
    exitDesktop: '退出桌面',
    exitDesktopFor: (identity: string) => `退出 ${identity}`,
    connectRemote: '连接',
    disconnectRemote: '断开',
    editConfig: '编辑',
    forwardMicrophone: '转发麦克风',
    micLive: '录音中',
    micOn: '已开启',
    micOff: '已关闭',
    micDemandedMuted: '远端应用正在请求麦克风（已关闭）',
    traySectionTitle: '远端托盘图标',
    trayLoading: '正在读取远端托盘图标…',
    trayEmpty: '当前远端没有活动的托盘图标',
    trayUnmapping: '正在取消映射…',
    trayMapping: '正在映射到本机托盘…',
    trayMapped: '已映射',
    statusOnline: '已连接',
    statusOffline: '未连接',
    statusConnecting: '正在连接',
    statusRestricted: '会话受限',
  },
  settingsTabs: {
    backToSearch: '返回搜索',
    tabListAria: '设置视图',
    remotes: '远端连接',
    localServer: '本机被控',
    general: '通用',
    manageTitle: '管理远端',
    serverTitle: '本机被控',
    generalTitle: '通用设置',
  },
  profiles: {
    pageAria: '远端连接',
    back: '返回',
    addTitle: '添加远端',
    editTitle: '编辑远端',
    deleteTitle: '删除远端',
    deleteConfirm: (name: string, active: boolean) =>
      `从这台电脑移除「${name}」？${active ? '该远端的连接和窗口映射将关闭。' : ''}`,
    cancel: '取消',
    confirmDelete: '确认删除',
    addMethodAria: '添加方式',
    modePair: '配对码连接',
    modeFile: '导入配对包 / 身份文件',
    nameLabel: '名称',
    namePairPlaceholder: '可选（默认采用远端主机名）',
    nameFilePlaceholder: '工作电脑',
    pairInputLabel: '地址或链接',
    pairInputPlaceholder: '192.168.1.10:24946 或 anyremote://pair?...',
    pairCodeLabel: '一次性配对码',
    pairCodePlaceholder: 'ABCD-EFGH-JKLM',
    addressLabel: '连接地址',
    addressPlaceholder: '192.168.1.10:24946',
    identityLabel: '身份文件',
    changeIdentityAria: '更换身份文件',
    pickIdentityAria: '选择身份文件',
    pickBundlePlaceholder: '选择 .anyremote.json 或 client.json…',
    pickClientPlaceholder: '选择 client.json…',
    bundleDetectedNote:
      '已识别单文件配对包，保存后将自动提取并托管客户端身份。',
    colorLabel: '标识颜色',
    colorGroupAria: '远端标识配色',
    customColor: '自定义颜色',
    autoConnectLabel: '启动时自动连接',
    allowMicrophoneLabel: '转发麦克风',
    activeEndpointNote: '断开后可更换连接地址和身份文件。',
    save: '保存',
    pairAndConnect: '配对并连接',
    saveAndConnect: '保存并连接',
    errMissingPairInput:
      '请输入远端连接地址或粘贴 anyremote://pair?... 配对链接。',
    errMissingPairCode: '请输入被控端显示的 12 位一次性配对码。',
    errMissingIdentity: '请选择这个远端的客户端身份文件。',
    addRemoteButton: '添加远端',
    refreshList: '刷新列表',
    emptyList: '还没有添加远端',
    listAria: '远端',
    statusOnline: '已连接',
    statusOffline: '未连接',
    statusConnecting: '连接中',
    statusRestricted: '受限',
    disconnect: '断开',
    connect: '连接',
    disconnectAria: (name: string) => `断开 ${name}`,
    connectAria: (name: string) => `连接 ${name}`,
    editAria: (name: string) => `编辑 ${name}`,
    editTooltip: '编辑远端',
    compatHostOlder: (
      hostVersion: string | null | undefined,
      clientVersion: string,
    ) =>
      hostVersion
        ? `宿主机版本较旧（${hostVersion} < 客户端 ${clientVersion}），建议升级宿主机以获得完整兼容性`
        : `宿主机版本较旧（早于客户端 ${clientVersion}），建议升级宿主机以获得完整兼容性`,
    compatClientOlder: (
      hostVersion: string | null | undefined,
      clientVersion: string,
    ) =>
      hostVersion
        ? `客户端版本较旧（${clientVersion} < 宿主机 ${hostVersion}），建议升级客户端以获得完整兼容性`
        : `客户端版本较旧，建议升级客户端以获得完整兼容性`,
    colors: {
      cobalt: '晴蓝',
      emerald: '森绿',
      amber: '暖琥珀',
      rose: '珊瑚红',
      violet: '鸢尾紫',
      teal: '碧青',
      cyan: '水青',
      magenta: '兰紫',
    } as Record<string, string>,
  },
  server: {
    pageAria: '本机被控',
    refreshAria: '刷新被控状态',
    refreshTitle: '刷新状态',
    heroAria: '被控运行状态',
    heroTitle: '允许受信任设备控制这台电脑',
    localAddresses: (addrs: string) => `本机地址：${addrs}`,
    status: {
      stopped: '未开启',
      starting: '启动中',
      running: '待命中',
      connected: '控制中',
      error: '需处理',
    } satisfies Record<LocalServerStatus, string>,
    statusDetail: (snap: LocalServerSnapshot): string => {
      const detail = localizeBackendDescription(snap.statusDetail, 'zh-CN');
      if (detail) return detail;
      switch (snap.status) {
        case 'stopped':
          return !snap.exclusiveReadiness.ready
            ? '完成下方系统服务与登录凭据配置即可开启'
            : '';
        case 'starting':
        case 'running':
        case 'connected':
          return '';
        case 'error':
          return '远程会话出现异常，请检查状态后重试';
      }
    },
    copied: (label: string) => `已复制${label}`,
    copyFailed: (label: string) => `无法复制${label}，请手动选择复制。`,
    retryStart: '重试启动',
    retryStartDone: '已请求重新启动远程会话',
    returnControl: '交还本机控制台',
    returnControlDone: '已将控制权交还本机控制台',
    disconnectAll: '断开所有远端',
    disconnectAllDone: '已断开当前活动的远端控制连接',
    stopServer: '停止被控',
    startServer: '开启被控',
    sectionExclusiveTitle: '系统服务与登录凭据',
    editServiceSetup: '修改凭据 / 更新服务',
    hideServiceSetup: '收起',
    serviceHeaderSub: '密码经本机 DPAPI 加密存储，不以明文落盘。',
    readinessService: '系统服务',
    readinessServiceRunning: '运行中',
    readinessServiceInstalled: '未运行',
    readinessServicePending: '待安装',
    readinessCred: '登录凭据',
    readinessCredReady: '已配置',
    readinessCredPending: '待配置',
    readinessRds: '远程桌面',
    readinessRdsUnsupported: '不支持',
    readinessRdsReady: '已就绪',
    readinessRdsAutoEnable: '自动开启',
    accountLabel: 'Windows 账户',
    passwordLabel: 'Windows 密码',
    passwordConfiguredPlaceholder: '已配置（留空则保持现有凭据）',
    passwordInitialPlaceholder: '输入该 Windows 账户登录密码（非 PIN）',
    setupPasswordMissing: '首次开启被控请输入当前 Windows 登录密码。',
    setupSuccess: '已完成系统服务与登录凭据配置',
    setupUpdateButton: '更新服务与凭据',
    setupEnableButton: '配置并开启被控',
    resetButton: '重置',
    resetConfirmText: '将卸载系统服务并清除登录凭据（已配对设备会保留）',
    resetConfirmAction: '确认重置',
    resetCancelAction: '取消',
    resetDone: '已重置系统服务与登录凭据',
    updateBannerTitle: '本机被控服务需要更新',
    updateBannerBody: (reasons: readonly string[]) => {
      const labels = reasons
        .map(
          (r) =>
            ({
              binaries: '新版本服务程序',
              config: '服务配置迁移',
              textService: '远端输入法组件',
              protocol: '协议版本同步',
            })[r],
        )
        .filter((v): v is string => Boolean(v));
      const detail = labels.length > 0 ? `（包含：${labels.join('、')}）` : '';
      return `检测到本机 AnyRemote 系统服务或配置落后于当前客户端版本${detail}。点击右侧按钮可一键更新，不会丢失现有登录凭据与已配对设备。`;
    },
    updateBannerAction: '立即更新服务',
    updateBannerDone: '已完成本机被控服务与配置更新',
    hostBinaryMissingWarning:
      '未在安装目录中找到 anyremote-windows-host.exe。请使用完整的 AnyRemote 安装包重新安装。',
    pairSectionTitle: '配对新控制设备',
    pairCardHint: '使用一次性配对码或配对包授权新设备',
    generateCode: '生成配对码',
    generateCodeDone: '已生成 5 分钟内有效的一次性配对码',
    exportBundle: '导出配对包…',
    exportDefaultDeviceName: '授权控制端',
    exportBundleDone: (path: string) => `已导出配对包：${path}`,
    pairingCodeHeading: '一次性配对码（单次有效）',
    pairingCodeAria: '当前配对码',
    copyCode: '复制配对码',
    copyCodeLabel: '配对码',
    copyLink: '复制配对链接',
    copyLinkLabel: '配对链接',
    closeCode: '关闭',
    closeCodeDone: '已关闭当前配对码',
    pairingHintBeforeAddr: '在控制端「添加远端」粘贴配对链接，或填写地址 ',
    pairingHintAfterAddr: ' 与上方配对码。',
    pairingHintEnableNote: '（请先点击上方「开启被控」以接受在线配对连接）',
    clientsSectionTitle: (count: number) => `已授权控制设备（${count}）`,
    clientsEmpty:
      '尚无已授权设备。生成一次性配对码或导出配对包即可授权新的控制端。',
    clientsListAria: '已授权设备',
    fingerprintPrefix: (fp: string) => `指纹 ${fp}…`,
    clientOnline: '在线',
    clientOffline: '离线',
    revoke: '吊销',
    revokeAria: (name: string) => `吊销 ${name}`,
    revokeDone: (name: string) => `已吊销设备「${name}」`,
    settingsSectionTitle: '连接设置',
    serverNameLabel: '本机名称',
    serverNamePlaceholder: '默认使用本机主机名',
    listenAddressLabel: '监听地址',
    saveEndpointButton: '保存',
    allowAppAudio: '传输远端应用音频',
    allowMicrophone: '转发麦克风',
    allowClipboardExchange: '共享剪贴板与文件',
    allowPasskey: '转发通行密钥（WebAuthn / Passkey）',
  },
  general: {
    pageAria: '通用设置',
    sectionLanguage: '界面语言',
    languageTitle: '显示语言',
    languageDesc: '立即生效于启动器、托盘、任务栏及系统弹窗。',
    languageDescMac: '立即生效于启动器、顶部菜单栏及系统弹窗。',
    languageSystem: '跟随系统',
    languageZhCn: '简体中文',
    languageEn: 'English',
    languageCurrentSystem: (effective: EffectiveLocale) =>
      effective === 'zh-CN' ? '简体中文' : 'English',
    sectionStartup: '启动与常驻',
    autostartLabel: '登录 Windows 后自动在后台启动 AnyRemote',
    autostartDesc: '驻留系统托盘并监听全局快捷键，不会自动弹出启动器窗口。',
    autostartLabelMac: '登录 macOS 后自动在后台启动 AnyRemote',
    autostartDescMac:
      '驻留顶部菜单栏并监听全局快捷键，不会自动弹出启动器窗口。',
    sectionAudio: '音频与麦克风',
    microphoneTitle: '麦克风设备',
    microphoneDesc: '开启远端转发麦克风时使用；仅在远端应用录音时按需采集。',
    microphoneSystemDefault: '系统默认设备',
    microphoneNoDevice: '未检测到可用麦克风',
    microphoneDisconnected: '已保存的设备当前未连接',
    sectionShortcuts: '快捷键',
    shortcutOpenLauncher: '唤起窗口启动器',
    shortcutOpenLauncherSub: '全局有效，可自定义或禁用',
    shortcutRecordHint:
      '按下组合键（需含 Win / Ctrl / Alt），Esc 取消，Backspace 禁用',
    shortcutRecordHintMac:
      '按下组合键（需含 ⌘ / ⌃ / ⌥），Esc 取消，Backspace 禁用',
    shortcutRecording: '请按下快捷键…',
    shortcutDisabled: '已禁用',
    shortcutEditAria: '修改唤起窗口启动器快捷键',
    shortcutDisable: '禁用',
    shortcutReset: '恢复默认',
    shortcutInvalidMod: '快捷键需包含 Win、Ctrl 或 Alt 修饰键。',
    shortcutInvalidModMac: '快捷键需包含 ⌘、⌃ 或 ⌥ 修饰键。',
    shortcutInvalidReserved: '该组合键为系统保留，请选择其他快捷键。',
    shortcutInvalidReservedMac: '该组合键为 macOS 系统保留，请选择其他快捷键。',
    shortcutInvalidKey: '不支持该按键，请使用字母、数字、空格或功能键。',
    shortcutOpenSettings: '打开设置',
    shortcutWindowActions: '打开当前窗口操作',
    shortcutDismiss: '返回上一级或关闭启动器',
    shortcutSwitchDesktop: '整桌面模式：切换本机虚拟桌面',
    shortcutDesktopBar: '整桌面模式：唤出顶部退出栏 / 直接退出',
    sectionAbout: '关于',
    versionLabel: '构建版本',
  },
  mappedWindow: {
    backToList: '返回窗口列表',
    closeLocalMapping: '关闭本地映射',
    stagePlaceholder: '远端画面将在连接后显示',
    demoProgress: '演示进度',
    progressStateAria: '进度状态',
    stateNormal: '正常',
    statePaused: '暂停',
    stateError: '错误',
    stateIndeterminate: '不确定',
  },
};

export type Messages = typeof zhCN;

const en: Messages = {
  app: {
    errorBoundaryTitle: 'Something went wrong',
    errorBoundaryBody: 'Reload the workspace and try again.',
    reload: 'Reload',
    windowUnavailable: 'Window unavailable',
    backToList: 'Back to window list',
    openAnyRemote: 'Open AnyRemote',
    bootErrorTitle: 'Unable to open workspace',
    bootLoadingTitle: 'Loading windows',
    retry: 'Retry',
    closeNotice: 'Dismiss notice',
  },
  launcher: {
    ariaLabel: 'AnyRemote Window Launcher',
    searchPlaceholder: 'Search windows or apps…',
    searchAriaLabel: 'Search windows or apps',
    clearSearch: 'Clear search',
    settingsButton: 'Settings',
    settingsTooltip: (modifier: string) => `Settings (${modifier}+,)`,
    settingsUpdateTooltip: (modifier: string) =>
      `Settings (${modifier}+,) · Local server update available`,
    chooseLaunchRemoteHeading: 'Choose remote to launch on',
    chooseLaunchRemoteAria: 'Launch remote',
    remoteMenuAria: (label: string) => `Remote menu for ${label}`,
    desktopOpenQuickAria: (label: string) => `Open full desktop for ${label}`,
    desktopFocusQuickAria: (label: string) => `Focus full desktop for ${label}`,
    speakerQuickAria: (label: string, enabled: boolean) =>
      enabled
        ? `Mute remote audio for ${label}`
        : `Unmute remote audio for ${label}`,
    speakerOnTooltip: 'Remote audio: On (click to mute)',
    speakerOffTooltip: 'Remote audio: Muted (click to unmute)',
    micQuickAria: (label: string, enabled: boolean, live: boolean) =>
      enabled
        ? live
          ? `Turn off microphone forwarding for ${label} (live)`
          : `Turn off microphone forwarding for ${label}`
        : `Turn on microphone forwarding for ${label}`,
    micLiveTooltip: 'Forward microphone: Live (click to mute)',
    micOnTooltip: 'Forward microphone: On (on demand, click to mute)',
    micOffTooltip: 'Forward microphone: Off (click to enable)',
    statusOffline: 'Offline',
    statusConnecting: 'Connecting',
    statusRestricted: 'Restricted',
    statusMapped: 'Mapped',
    statusMapping: 'Mapping…',
    statusLaunching: 'Launching…',
    micLiveBadge: 'Mic live',
    progressAria: 'Remote task progress',
    primaryLaunchApp: 'Launch App',
    primaryFocusDesktop: 'Focus Desktop',
    primaryOpenDesktop: 'Open Desktop',
    primaryFocusWindow: 'Focus Window',
    primaryMapWindow: 'Map Window',
    primaryConnect: 'Connect',
    primaryConnecting: 'Connecting…',
    connectAction: 'Connect',
    connectRemoteAria: (label: string) => `Connect ${label}`,
    primaryMappingPending: 'Mapping…',
    primaryOpeningDesktopPending: 'Opening Desktop…',
    rowAria: (
      title: string,
      subtitle: string,
      mapped: boolean,
      primary: string,
    ) => `${title}, ${subtitle}, ${mapped ? 'Mapped, ' : ''}${primary}`,
    emptyNoPathAllowed:
      'No connected remote permits launching by executable path',
    emptyNeedFullExePath:
      'Enter the full path to a .exe file on the remote disk',
    emptyConnecting: 'Connecting to remote…',
    emptyOffline: 'Remote is currently offline',
    emptyNoRemotes: 'No remote connected yet',
    emptySearching: 'Searching apps…',
    emptySearchIncomplete: 'App search did not complete',
    emptyNoResults: 'No windows or apps found',
    emptyNoWindows: 'No windows available',
    addRemote: 'Add Remote',
    searchFailedSuffix: ' app search failed',
    searchJoinSep: ', ',
    searchTruncatedHint: 'Keep typing to narrow search results',
    panelActionsAria: 'Window actions',
    backToRemoteMenu: 'Back to remote menu',
    backToPreview: 'Back to preview',
    backToList: 'Back to list',
    actionsGroupAria: 'Actions',
    actionsButton: 'Actions',
    switchingMic: 'Switching microphone…',
    transferring: 'Transferring…',
    clipboardPulled: 'Local clipboard updated',
    clipboardPushed: 'Sent to remote clipboard',
    previewHeading: 'Window Preview',
    previewDemo: 'Demo',
    pickRemoteHint: 'Choose remote',
    srActionsCount: (n: number) => `${n} actions`,
    srResultsCount: (n: number) => `${n} results`,
    actionGroupMapping: 'Mapping',
    actionUnmap: 'Unmap',
    actionExitDesktop: 'Exit Desktop',
    actionGroupClipboard: 'Clipboard',
    actionCancelTransfer: 'Cancel transfer',
    actionPushClipboard: 'Send local clipboard',
    actionPullClipboard: 'Pull remote clipboard',
    actionSendFiles: 'Send files to remote clipboard…',
    actionSendFolders: 'Send folders to remote clipboard…',
    actionGroupAudio: 'Audio',
    actionMicOff: 'Turn off local microphone',
    actionMicOn: 'Turn on local microphone',
    actionGroupRemoteApp: 'Remote App',
    actionCloseApp: 'Request closing remote app',
  },
  items: {
    primaryDisplay: 'Primary Display',
    display: 'Display',
    windowOrdinal: (ordinal: number, appName: string) =>
      `Window ${ordinal} · ${appName}`,
    launchRemoteApp: 'Launch remote app',
    launchExecutable: (exe: string) => `Launch ${exe}`,
  },
  thumbnail: {
    alt: (title: string) => `Thumbnail of ${title}`,
    empty: 'No window preview',
    unavailable: 'Preview unavailable',
    loading: 'Loading preview…',
  },
  remoteMenu: {
    backToList: 'Back to list',
    focusDesktop: 'Focus Desktop',
    openDesktop: 'Open Desktop',
    focusingDesktop: 'Focusing desktop…',
    openingDesktop: 'Opening desktop…',
    displayFallback: (index: number) => `Display ${index}`,
    displayDuplicate: (name: string, index: number) => `${name} (${index})`,
    primaryPrefix: 'Primary · ',
    desktopActions: 'Desktop actions',
    desktopActionsFor: (identity: string) => `Desktop actions for ${identity}`,
    exitDesktop: 'Exit Desktop',
    exitDesktopFor: (identity: string) => `Exit ${identity}`,
    connectRemote: 'Connect',
    disconnectRemote: 'Disconnect',
    editConfig: 'Edit',
    forwardMicrophone: 'Forward microphone',
    micLive: 'Live',
    micOn: 'On',
    micOff: 'Off',
    micDemandedMuted: 'Remote app is requesting mic (turned off)',
    traySectionTitle: 'Remote Tray Icons',
    trayLoading: 'Loading remote tray icons…',
    trayEmpty: 'No active tray icons on this remote',
    trayUnmapping: 'Unmapping…',
    trayMapping: 'Mirroring to local tray…',
    trayMapped: 'Mapped',
    statusOnline: 'Connected',
    statusOffline: 'Disconnected',
    statusConnecting: 'Connecting',
    statusRestricted: 'Session restricted',
  },
  settingsTabs: {
    backToSearch: 'Back to search',
    tabListAria: 'Settings views',
    remotes: 'Remotes',
    localServer: 'This PC',
    general: 'General',
    manageTitle: 'Manage Remotes',
    serverTitle: 'This PC',
    generalTitle: 'General Settings',
  },
  profiles: {
    pageAria: 'Remotes',
    back: 'Back',
    addTitle: 'Add Remote',
    editTitle: 'Edit Remote',
    deleteTitle: 'Remove Remote',
    deleteConfirm: (name: string, active: boolean) =>
      `Remove "${name}" from this PC?${active ? ' Its connection and mapped windows will close.' : ''}`,
    cancel: 'Cancel',
    confirmDelete: 'Remove',
    addMethodAria: 'Add method',
    modePair: 'Pairing Code',
    modeFile: 'Import Bundle / Identity File',
    nameLabel: 'Name',
    namePairPlaceholder: 'Optional (defaults to remote hostname)',
    nameFilePlaceholder: 'Work PC',
    pairInputLabel: 'Address or URI',
    pairInputPlaceholder: '192.168.1.10:24946 or anyremote://pair?...',
    pairCodeLabel: 'One-Time Code',
    pairCodePlaceholder: 'ABCD-EFGH-JKLM',
    addressLabel: 'Address',
    addressPlaceholder: '192.168.1.10:24946',
    identityLabel: 'Identity File',
    changeIdentityAria: 'Change identity file',
    pickIdentityAria: 'Select identity file',
    pickBundlePlaceholder: 'Choose .anyremote.json or client.json…',
    pickClientPlaceholder: 'Choose client.json…',
    bundleDetectedNote:
      'Pairing bundle detected. Client identity will be extracted and managed automatically on save.',
    colorLabel: 'Accent Color',
    colorGroupAria: 'Remote accent color',
    customColor: 'Custom color',
    autoConnectLabel: 'Connect automatically on startup',
    allowMicrophoneLabel: 'Forward microphone',
    activeEndpointNote:
      'Disconnect before changing the address or identity file.',
    save: 'Save',
    pairAndConnect: 'Pair & Connect',
    saveAndConnect: 'Save & Connect',
    errMissingPairInput:
      'Enter a remote address or paste an anyremote://pair?... link.',
    errMissingPairCode:
      'Enter the 12-character one-time pairing code shown on the host.',
    errMissingIdentity: 'Choose a client identity file for this remote.',
    addRemoteButton: 'Add Remote',
    refreshList: 'Refresh',
    emptyList: 'No remotes added yet',
    listAria: 'Remotes',
    statusOnline: 'Connected',
    statusOffline: 'Disconnected',
    statusConnecting: 'Connecting',
    statusRestricted: 'Restricted',
    disconnect: 'Disconnect',
    connect: 'Connect',
    disconnectAria: (name: string) => `Disconnect ${name}`,
    connectAria: (name: string) => `Connect ${name}`,
    editAria: (name: string) => `Edit ${name}`,
    editTooltip: 'Edit remote',
    compatHostOlder: (
      hostVersion: string | null | undefined,
      clientVersion: string,
    ) =>
      hostVersion
        ? `Host version is older (${hostVersion} < client ${clientVersion}). Update the host for full compatibility.`
        : `Host build is older than this client (${clientVersion}). Update the host for full compatibility.`,
    compatClientOlder: (
      hostVersion: string | null | undefined,
      clientVersion: string,
    ) =>
      hostVersion
        ? `Client version is older (${clientVersion} < host ${hostVersion}). Update this client for full compatibility.`
        : `Client version is older than the host. Update this client for full compatibility.`,
    colors: {
      cobalt: 'Azure',
      emerald: 'Meadow',
      amber: 'Amber',
      rose: 'Coral',
      violet: 'Iris',
      teal: 'Mint',
      cyan: 'Aqua',
      magenta: 'Orchid',
    } as Record<string, string>,
  },
  server: {
    pageAria: 'This PC',
    refreshAria: 'Refresh host status',
    refreshTitle: 'Refresh status',
    heroAria: 'Host status',
    heroTitle: 'Allow trusted devices to control this PC',
    localAddresses: (addrs: string) => `Local addresses: ${addrs}`,
    status: {
      stopped: 'Off',
      starting: 'Starting',
      running: 'Ready',
      connected: 'Active',
      error: 'Action Needed',
    } satisfies Record<LocalServerStatus, string>,
    statusDetail: (snap: LocalServerSnapshot): string => {
      const detail = localizeBackendDescription(snap.statusDetail, 'en');
      if (detail) return detail;
      switch (snap.status) {
        case 'stopped':
          return !snap.exclusiveReadiness.ready
            ? 'Complete service and credential setup below to turn on.'
            : '';
        case 'starting':
        case 'running':
        case 'connected':
          return '';
        case 'error':
          return 'The remote session needs attention. Check status and retry.';
      }
    },
    copied: (label: string) => `${label} copied`,
    copyFailed: (label: string) =>
      `Unable to copy ${label}. Please copy it manually.`,
    retryStart: 'Retry Start',
    retryStartDone: 'Requested restart of the remote session',
    returnControl: 'Return to Local Console',
    returnControlDone: 'Returned control to the local console',
    disconnectAll: 'Disconnect All',
    disconnectAllDone: 'Disconnected all active remote clients',
    stopServer: 'Turn Off',
    startServer: 'Turn On',
    sectionExclusiveTitle: 'System Service & Credentials',
    editServiceSetup: 'Edit Credentials / Service',
    hideServiceSetup: 'Collapse',
    serviceHeaderSub: 'Encrypted locally via DPAPI; never saved in plaintext.',
    readinessService: 'System Service',
    readinessServiceRunning: 'Running',
    readinessServiceInstalled: 'Stopped',
    readinessServicePending: 'Not Installed',
    readinessCred: 'Credential',
    readinessCredReady: 'Configured',
    readinessCredPending: 'Not Configured',
    readinessRds: 'Remote Desktop',
    readinessRdsUnsupported: 'Unsupported',
    readinessRdsReady: 'Ready',
    readinessRdsAutoEnable: 'Auto-enabled',
    accountLabel: 'Windows Account',
    passwordLabel: 'Windows Password',
    passwordConfiguredPlaceholder: 'Configured (leave blank to keep current)',
    passwordInitialPlaceholder: 'Enter Windows account password (not PIN)',
    setupPasswordMissing:
      'Enter your Windows account password to set up remote access.',
    setupSuccess: 'System service and credentials configured',
    setupUpdateButton: 'Update Service',
    setupEnableButton: 'Configure & Turn On',
    resetButton: 'Reset',
    resetConfirmText:
      'Uninstalls the service and clears credentials (paired devices stay).',
    resetConfirmAction: 'Confirm Reset',
    resetCancelAction: 'Cancel',
    resetDone: 'System service and credentials reset',
    updateBannerTitle: 'Local Host Service Update Available',
    updateBannerBody: (reasons: readonly string[]) => {
      const labels = reasons
        .map(
          (r) =>
            ({
              binaries: 'updated host binaries',
              config: 'service configuration migration',
              textService: 'remote IME text service',
              protocol: 'protocol version sync',
            })[r],
        )
        .filter((v): v is string => Boolean(v));
      const detail = labels.length > 0 ? ` (${labels.join(', ')})` : '';
      return `The installed AnyRemote Windows service is behind this app version${detail}. Update now to stay compatible — existing credentials and paired devices are preserved.`;
    },
    updateBannerAction: 'Update Service',
    updateBannerDone: 'Local host service and configuration updated',
    hostBinaryMissingWarning:
      'anyremote-windows-host.exe was not found in the installation directory. Reinstall AnyRemote using the full installer.',
    pairSectionTitle: 'Pair New Client Device',
    pairCardHint: 'Authorize a device with a one-time code or bundle',
    generateCode: 'Pairing Code',
    generateCodeDone: 'Generated a one-time pairing code valid for 5 minutes',
    exportBundle: 'Export Bundle…',
    exportDefaultDeviceName: 'Authorized Client',
    exportBundleDone: (path: string) => `Exported pairing bundle: ${path}`,
    pairingCodeHeading: 'One-Time Pairing Code (Single Use)',
    pairingCodeAria: 'Active pairing code',
    copyCode: 'Copy Code',
    copyCodeLabel: 'pairing code',
    copyLink: 'Copy Link',
    copyLinkLabel: 'pairing link',
    closeCode: 'Close',
    closeCodeDone: 'Closed active pairing code',
    pairingHintBeforeAddr:
      'Paste the pairing link in Add Remote on the client, or enter address ',
    pairingHintAfterAddr: ' with the code above.',
    pairingHintEnableNote:
      ' (Turn On remote access above to accept online pairing connections.)',
    clientsSectionTitle: (count: number) => `Authorized Devices (${count})`,
    clientsEmpty:
      'No authorized devices yet. Generate a one-time code or export a pairing bundle to authorize a client.',
    clientsListAria: 'Authorized devices',
    fingerprintPrefix: (fp: string) => `Fingerprint ${fp}…`,
    clientOnline: 'Online',
    clientOffline: 'Offline',
    revoke: 'Revoke',
    revokeAria: (name: string) => `Revoke ${name}`,
    revokeDone: (name: string) => `Revoked "${name}"`,
    settingsSectionTitle: 'Connection Settings',
    serverNameLabel: 'Device Name',
    serverNamePlaceholder: 'Defaults to PC name',
    listenAddressLabel: 'Listen Address',
    saveEndpointButton: 'Save',
    allowAppAudio: 'Stream remote app audio',
    allowMicrophone: 'Forward microphone',
    allowClipboardExchange: 'Share clipboard and files',
    allowPasskey: 'Forward passkeys (WebAuthn)',
  },
  general: {
    pageAria: 'General Settings',
    sectionLanguage: 'Language',
    languageTitle: 'Display Language',
    languageDesc:
      'Applies immediately to the Launcher, tray menu, Jump Lists, and native dialogs.',
    languageDescMac:
      'Applies immediately to the Launcher, menu bar, and native dialogs.',
    languageSystem: 'Follow system',
    languageZhCn: '简体中文',
    languageEn: 'English',
    languageCurrentSystem: (effective: EffectiveLocale) =>
      effective === 'zh-CN' ? '简体中文' : 'English',
    sectionStartup: 'Startup',
    autostartLabel: 'Start AnyRemote in background when signing in to Windows',
    autostartDesc:
      'Keeps AnyRemote in the system tray for instant hotkey access without opening the Launcher on sign-in.',
    autostartLabelMac: 'Start AnyRemote in background when signing in to macOS',
    autostartDescMac:
      'Keeps AnyRemote in the menu bar for instant hotkey access without opening the Launcher on sign-in.',
    sectionAudio: 'Audio & Microphone',
    microphoneTitle: 'Microphone Device',
    microphoneDesc:
      'Used when forwarding your microphone to a remote; captures on demand only while a remote app records.',
    microphoneSystemDefault: 'System default',
    microphoneNoDevice: 'No microphone detected',
    microphoneDisconnected: 'Saved device currently disconnected',
    sectionShortcuts: 'Keyboard Shortcuts',
    shortcutOpenLauncher: 'Open Launcher',
    shortcutOpenLauncherSub: 'Global hotkey, customizable or optional',
    shortcutRecordHint:
      'Press a chord with Win, Ctrl, or Alt · Esc to cancel · Backspace to disable',
    shortcutRecordHintMac:
      'Press a chord with ⌘, ⌃, or ⌥ · Esc to cancel · Backspace to disable',
    shortcutRecording: 'Press shortcut…',
    shortcutDisabled: 'Disabled',
    shortcutEditAria: 'Change Open Launcher shortcut',
    shortcutDisable: 'Disable',
    shortcutReset: 'Reset',
    shortcutInvalidMod: 'Shortcut must include Win, Ctrl, or Alt.',
    shortcutInvalidModMac: 'Shortcut must include ⌘, ⌃, or ⌥.',
    shortcutInvalidReserved: 'That chord is reserved by Windows.',
    shortcutInvalidReservedMac: 'That chord is reserved by macOS.',
    shortcutInvalidKey:
      'Unsupported key. Use a letter, number, Space, or F1–F12.',
    shortcutOpenSettings: 'Open Settings',
    shortcutWindowActions: 'Open window actions',
    shortcutDismiss: 'Go back or dismiss Launcher',
    shortcutSwitchDesktop: 'Full Desktop: switch local virtual desktop',
    shortcutDesktopBar: 'Full Desktop: show exit bar / exit desktop',
    sectionAbout: 'About',
    versionLabel: 'Build Version',
  },
  mappedWindow: {
    backToList: 'Back to window list',
    closeLocalMapping: 'Close local mapping',
    stagePlaceholder: 'Remote video will appear once connected',
    demoProgress: 'Demo progress',
    progressStateAria: 'Progress state',
    stateNormal: 'Normal',
    statePaused: 'Paused',
    stateError: 'Error',
    stateIndeterminate: 'Indeterminate',
  },
};

export const MESSAGES: Record<EffectiveLocale, Messages> = {
  'zh-CN': zhCN,
  en,
};

export function resolveBrowserLocale(
  language = typeof navigator !== 'undefined' ? navigator.language : 'zh-CN',
): EffectiveLocale {
  return language.toLowerCase().startsWith('zh') ? 'zh-CN' : 'en';
}

const IDLE_OFFLINE_DESCRIPTIONS = new Set([
  '尚未连接。',
  '已断开连接。',
  '未连接。',
  'Not connected yet.',
  'Disconnected.',
  'Not connected.',
]);

export function isIdleOfflineDescription(description?: string | null): boolean {
  if (!description) return true;
  return IDLE_OFFLINE_DESCRIPTIONS.has(description.trim());
}

const EN_BACKEND_DESCRIPTIONS: Record<string, string> = {
  '尚未连接。': 'Not connected yet.',
  '已断开连接。': 'Disconnected.',
  '未连接。': 'Not connected.',
  '正在连接 Windows Remote…': 'Connecting to remote…',
  '正在唤醒远端独占会话…': 'Waking exclusive remote session…',
  '正在等待远端独占会话就绪…': 'Waiting for exclusive remote session…',
  '远端电脑正在本地使用此会话。':
    'The remote PC is using this session locally.',
  '已将会话控制权交还给远端电脑。':
    'Returned session control to the remote PC.',
  '正在将控制权交还给远端电脑。': 'Returning control to the remote PC.',
  '远端电脑已主动断开连接。': 'Disconnected by the remote PC.',
  'Windows Remote 连接已关闭。': 'Remote connection closed.',
  'Windows Remote 已停止，请检查客户端身份文件和图形设备后重试。':
    'Remote session stopped. Check the client identity file and graphics device, then retry.',
  'Windows Remote 初始化失败，请检查客户端身份文件和图形设备后重试。':
    'Failed to initialize remote session. Check the client identity file and graphics device, then retry.',
  '远端正在恢复普通桌面。': 'Remote is restoring the normal desktop.',
  '远端已切换至 Windows 登录桌面，窗口映射已暂停。':
    'Remote switched to the Windows sign-in desktop; window mapping paused.',
  '远端已切换桌面，窗口映射已暂停。':
    'Remote switched desktops; window mapping paused.',
  '暂时无法确认远端的活动桌面。': 'Unable to verify the active remote desktop.',
  '正在确认远端的活动桌面…': 'Checking the active remote desktop…',
  '远端正在显示受保护的系统界面，映射已暂停。':
    'Remote is showing a protected system screen; mapping paused.',
  '远端 Windows 会话已锁定。': 'Remote Windows session is locked.',
  '远端 Windows 会话已结束或断开。':
    'Remote Windows session ended or disconnected.',
  '等待 Windows 会话允许远程访问。':
    'Waiting for the Windows session to allow remote access.',
  '与宿主机协议版本不兼容，请将客户端与宿主机升级到一致版本后重试。':
    'Incompatible protocol version with host. Update both AnyRemote client and host to matching versions, then retry.',
  '与宿主机配对协议版本不兼容，请将客户端与宿主机升级到一致版本后重试。':
    'Incompatible pairing protocol version with host. Update both AnyRemote client and host to matching versions, then retry.',
  未找到当前登录的本地用户会话: 'No active local Windows user session found.',
};

const ZH_DISCONNECT_PREFIX = 'Windows Remote 连接已断开：';
const ZH_HOST_EXITED_PREFIX = '虚拟屏独占会话宿主机进程已退出（exit=';

export function localizeBackendDescription(
  description: string | undefined | null,
  locale: EffectiveLocale,
): string {
  const trimmed = description?.trim() ?? '';
  if (!trimmed || locale === 'zh-CN') return trimmed;
  const exact = EN_BACKEND_DESCRIPTIONS[trimmed];
  if (exact) return exact;
  if (trimmed.startsWith(ZH_DISCONNECT_PREFIX)) {
    const reason = trimmed.slice(ZH_DISCONNECT_PREFIX.length).trim();
    return reason
      ? `Remote connection lost: ${reason}`
      : 'Remote connection lost.';
  }
  if (trimmed.startsWith(ZH_HOST_EXITED_PREFIX)) {
    const rest = trimmed
      .slice(ZH_HOST_EXITED_PREFIX.length)
      .replace(/）。?$/, '');
    return `Exclusive virtual session host exited (exit=${rest}).`;
  }
  return trimmed;
}
