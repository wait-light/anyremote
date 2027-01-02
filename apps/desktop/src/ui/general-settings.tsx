import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
} from 'react';
import { Check, ChevronDown } from 'lucide-react';
import type { SettingsTab } from '../domain/gateway';
import type {
  EffectiveLocale,
  LanguagePreference,
  MicrophoneDevice,
} from '../domain/model';
import { useI18n } from '../i18n/context';
import type { Messages } from '../i18n/messages';
import { errorMessage } from '../state/directory';
import { SettingsHeader } from './settings-tabs';

const DEFAULT_LAUNCHER_SHORTCUT = 'Win+R';

interface ConcreteLanguageOption {
  value: EffectiveLocale;
  nativeLabel: string;
}

const CONCRETE_LANGUAGES: readonly ConcreteLanguageOption[] = [
  { value: 'zh-CN', nativeLabel: '简体中文' },
  { value: 'en', nativeLabel: 'English' },
];

function nativeLanguageLabel(locale: EffectiveLocale): string {
  return (
    CONCRETE_LANGUAGES.find((entry) => entry.value === locale)?.nativeLabel ??
    locale
  );
}

const PUNCTUATION_CODES: Record<string, string> = {
  Backquote: '`',
  Minus: '-',
  Equal: '=',
  BracketLeft: '[',
  BracketRight: ']',
  Backslash: '\\',
  Semicolon: ';',
  Quote: "'",
  Comma: ',',
  Period: '.',
  Slash: '/',
};

const MODIFIER_KEYS = new Set([
  'Meta',
  'OS',
  'Control',
  'Alt',
  'Shift',
  'AltGraph',
]);

function domEventKeyName(e: KeyboardEvent<HTMLElement>): string | null {
  if (/^Key[A-Z]$/.test(e.code)) return e.code.slice(3);
  if (/^Digit[0-9]$/.test(e.code)) return e.code.slice(5);
  if (e.code === 'Space') return 'Space';
  if (/^F([1-9]|1[0-2])$/.test(e.code)) return e.code;
  if (e.code in PUNCTUATION_CODES) return PUNCTUATION_CODES[e.code]!;
  if (e.key === ' ') return 'Space';
  if (/^[a-zA-Z0-9]$/.test(e.key)) return e.key.toUpperCase();
  if (/^F([1-9]|1[0-2])$/i.test(e.key)) return e.key.toUpperCase();
  if (Object.values(PUNCTUATION_CODES).includes(e.key)) return e.key;
  return null;
}

function localizeShortcutError(
  reason: string,
  t: Messages['general'],
  isMac: boolean,
): string {
  const lower = reason.toLowerCase();
  if (lower.includes('win, ctrl, or alt')) {
    return isMac ? t.shortcutInvalidModMac : t.shortcutInvalidMod;
  }
  if (lower.includes('reserved')) {
    return isMac ? t.shortcutInvalidReservedMac : t.shortcutInvalidReserved;
  }
  if (lower.includes('unsupported')) return t.shortcutInvalidKey;
  return reason;
}

function formatShortcutPart(part: string, isMac: boolean): string {
  if (!isMac) return part;
  switch (part) {
    case 'Win':
      return '⌘';
    case 'Ctrl':
      return '⌃';
    case 'Alt':
      return '⌥';
    case 'Shift':
      return '⇧';
    default:
      return part;
  }
}

export function GeneralSettingsPanel({
  showRemotes,
  showServer,
  serverBadge = false,
  showAutostart,
  onSelectTab,
  close,
}: {
  showRemotes: boolean;
  showServer: boolean;
  serverBadge?: boolean;
  showAutostart: boolean;
  onSelectTab: (tab: SettingsTab) => void;
  close: () => void;
}) {
  const id = useId();
  const {
    locale,
    preference,
    settings,
    t,
    setLanguage,
    setAutostart,
    setLauncherShortcut,
    setMicrophoneDevice,
    settingsGateway,
  } = useI18n();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const tabRef = useRef<HTMLButtonElement>(null);
  const recorderRef = useRef<HTMLButtonElement>(null);
  const langMenuContainerRef = useRef<HTMLDivElement>(null);
  const langTriggerRef = useRef<HTMLButtonElement>(null);
  const langOptionRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const pendingLangTriggerFocusRef = useRef(false);
  const micMenuContainerRef = useRef<HTMLDivElement>(null);
  const micTriggerRef = useRef<HTMLButtonElement>(null);
  const micOptionRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const pendingMicTriggerFocusRef = useRef(false);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState('');
  const [recording, setRecording] = useState(false);
  const [shortcutError, setShortcutError] = useState('');
  const [langMenuOpen, setLangMenuOpen] = useState(false);
  const [langActiveIndex, setLangActiveIndex] = useState(0);
  const [micDevices, setMicDevices] = useState<MicrophoneDevice[]>([]);
  const [micLoaded, setMicLoaded] = useState(false);
  const [micMenuOpen, setMicMenuOpen] = useState(false);
  const [micActiveIndex, setMicActiveIndex] = useState(0);
  const isMac = /Mac|iPhone|iPad/.test(navigator.platform);
  const modifier = isMac ? '⌘' : 'Ctrl';

  const currentShortcut =
    settings === null ? DEFAULT_LAUNCHER_SHORTCUT : settings.launcherShortcut;
  const selectedMicId = settings?.microphoneDeviceId ?? null;
  const usesNativeRecorder =
    !isMac && Boolean(settingsGateway?.setShortcutRecording);

  const refreshMicrophones = useCallback(() => {
    const listMicrophones = settingsGateway?.listMicrophones;
    if (!listMicrophones) return;
    void listMicrophones()
      .then((devices) => {
        setMicDevices(devices);
        setMicLoaded(true);
      })
      .catch(() => {
        setMicLoaded(true);
      });
  }, [settingsGateway]);

  useEffect(() => {
    refreshMicrophones();
    window.addEventListener('focus', refreshMicrophones);
    return () => {
      window.removeEventListener('focus', refreshMicrophones);
    };
  }, [refreshMicrophones]);

  useLayoutEffect(() => {
    (tabRef.current ?? headingRef.current)?.focus({ preventScroll: true });
  }, []);

  const runChange = useCallback(async (task: () => Promise<void>) => {
    setWorking(true);
    setError('');
    try {
      await task();
    } catch (cause) {
      setError(errorMessage(cause));
    } finally {
      setWorking(false);
    }
  }, []);

  const stopRecording = useCallback(() => {
    setRecording(false);
    setShortcutError('');
    if (settingsGateway?.setShortcutRecording) {
      void settingsGateway.setShortcutRecording(false).catch(() => {});
    }
  }, [settingsGateway]);

  const startRecording = useCallback(() => {
    if (working) return;
    setError('');
    setShortcutError('');
    setRecording(true);
    recorderRef.current?.focus({ preventScroll: true });
    if (settingsGateway?.setShortcutRecording) {
      void settingsGateway.setShortcutRecording(true).catch((cause) => {
        setRecording(false);
        setError(errorMessage(cause));
      });
    }
  }, [settingsGateway, working]);

  useEffect(() => {
    if (!recording) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;

    if (settingsGateway?.subscribeShortcutRecord) {
      void settingsGateway
        .subscribeShortcutRecord({
          onRecorded: (shortcut) => {
            if (disposed) return;
            setRecording(false);
            setShortcutError('');
            void runChange(() => setLauncherShortcut(shortcut));
          },
          onCancelled: () => {
            if (disposed) return;
            setRecording(false);
            setShortcutError('');
          },
          onInvalid: (reason) => {
            if (disposed) return;
            setShortcutError(localizeShortcutError(reason, t.general, isMac));
          },
        })
        .then((stop) => {
          if (disposed) stop();
          else unlisten = stop;
        })
        .catch(() => {});
    }

    const onWindowBlur = () => {
      if (!disposed) stopRecording();
    };
    window.addEventListener('blur', onWindowBlur);

    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener('blur', onWindowBlur);
      if (settingsGateway?.setShortcutRecording) {
        void settingsGateway.setShortcutRecording(false).catch(() => {});
      }
    };
  }, [
    isMac,
    recording,
    settingsGateway,
    setLauncherShortcut,
    runChange,
    stopRecording,
    t.general,
  ]);

  function handleRecorderKeyDown(e: KeyboardEvent<HTMLButtonElement>) {
    if (!recording || usesNativeRecorder) return;
    e.preventDefault();
    e.stopPropagation();
    if (MODIFIER_KEYS.has(e.key)) return;

    const noMods = !e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey;
    if (noMods && e.key === 'Escape') {
      stopRecording();
      return;
    }
    if (noMods && (e.key === 'Backspace' || e.key === 'Delete')) {
      setRecording(false);
      setShortcutError('');
      void runChange(() => setLauncherShortcut(''));
      return;
    }

    const keyName = domEventKeyName(e);
    if (!keyName) {
      setShortcutError(t.general.shortcutInvalidKey);
      return;
    }
    if (!e.metaKey && !e.ctrlKey && !e.altKey) {
      setShortcutError(
        isMac ? t.general.shortcutInvalidModMac : t.general.shortcutInvalidMod,
      );
      return;
    }
    if (
      (e.altKey &&
        !e.metaKey &&
        !e.ctrlKey &&
        !e.shiftKey &&
        keyName === 'F4') ||
      (e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && keyName === 'L')
    ) {
      setShortcutError(
        isMac
          ? t.general.shortcutInvalidReservedMac
          : t.general.shortcutInvalidReserved,
      );
      return;
    }

    const parts: string[] = [];
    if (e.metaKey) parts.push('Win');
    if (e.ctrlKey) parts.push('Ctrl');
    if (e.altKey) parts.push('Alt');
    if (e.shiftKey) parts.push('Shift');
    parts.push(keyName);

    setRecording(false);
    setShortcutError('');
    void runChange(() => setLauncherShortcut(parts.join('+')));
  }

  const languageOptions: {
    value: LanguagePreference;
    label: string;
    detail?: string;
    dividerAfter?: boolean;
  }[] = [
    {
      value: 'system',
      label: t.general.languageSystem,
      detail: nativeLanguageLabel(locale),
      dividerAfter: true,
    },
    ...CONCRETE_LANGUAGES.map((entry) => ({
      value: entry.value as LanguagePreference,
      label: entry.nativeLabel,
    })),
  ];

  const selectedLanguageIndex = Math.max(
    0,
    languageOptions.findIndex((opt) => opt.value === preference),
  );
  const resolvedSystemLabel = nativeLanguageLabel(locale);

  const closeLangMenu = useCallback((restoreFocus = false) => {
    setLangMenuOpen(false);
    if (restoreFocus) {
      queueMicrotask(() => langTriggerRef.current?.focus());
    }
  }, []);

  const openLangMenu = useCallback(
    (initialIndex?: number) => {
      if (working) return;
      const idx = initialIndex ?? selectedLanguageIndex;
      setLangActiveIndex(idx);
      setLangMenuOpen(true);
      queueMicrotask(() => langOptionRefs.current[idx]?.focus());
    },
    [working, selectedLanguageIndex],
  );

  useEffect(() => {
    if (!langMenuOpen) return;

    function handlePointerDown(event: MouseEvent) {
      if (
        langMenuContainerRef.current &&
        !langMenuContainerRef.current.contains(event.target as Node)
      ) {
        setLangMenuOpen(false);
      }
    }

    function handleWindowBlur() {
      setLangMenuOpen(false);
    }

    document.addEventListener('mousedown', handlePointerDown);
    window.addEventListener('blur', handleWindowBlur);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      window.removeEventListener('blur', handleWindowBlur);
    };
  }, [langMenuOpen]);

  useEffect(() => {
    if (!working && !langMenuOpen && pendingLangTriggerFocusRef.current) {
      pendingLangTriggerFocusRef.current = false;
      langTriggerRef.current?.focus();
    }
  }, [working, langMenuOpen, preference]);

  function selectLanguageOption(value: LanguagePreference) {
    pendingLangTriggerFocusRef.current = true;
    closeLangMenu(false);
    if (value !== preference) {
      void runChange(() => setLanguage(value));
    }
  }

  function handleLangTriggerKeyDown(e: KeyboardEvent<HTMLButtonElement>) {
    if (working) return;
    if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      e.stopPropagation();
      openLangMenu(selectedLanguageIndex);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      e.stopPropagation();
      openLangMenu(languageOptions.length - 1);
    }
  }

  function handleLangListboxKeyDown(e: KeyboardEvent<HTMLDivElement>) {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      closeLangMenu(true);
      return;
    }
    if (e.key === 'Tab') {
      closeLangMenu(false);
      return;
    }
    if (
      e.key === 'ArrowDown' ||
      e.key === 'ArrowUp' ||
      e.key === 'Home' ||
      e.key === 'End'
    ) {
      e.preventDefault();
      e.stopPropagation();
      const count = languageOptions.length;
      const next =
        e.key === 'Home'
          ? 0
          : e.key === 'End'
            ? count - 1
            : e.key === 'ArrowDown'
              ? (langActiveIndex + 1) % count
              : (langActiveIndex - 1 + count) % count;
      setLangActiveIndex(next);
      langOptionRefs.current[next]?.focus();
    }
  }

  const shortcutParts = currentShortcut
    ? currentShortcut.split('+').filter(Boolean)
    : [];

  const defaultMicDevice = micDevices.find((d) => d.isDefault) ?? micDevices[0];
  const matchedSelectedMic = selectedMicId
    ? micDevices.find((d) => d.id === selectedMicId)
    : null;
  const micOptions: {
    value: string;
    label: string;
    detail?: string;
    dividerAfter?: boolean;
  }[] = [
    {
      value: '',
      label: t.general.microphoneSystemDefault,
      detail: defaultMicDevice?.name,
      dividerAfter: micDevices.length > 0 || Boolean(selectedMicId),
    },
    ...(selectedMicId && !matchedSelectedMic
      ? [
          {
            value: selectedMicId,
            label: t.general.microphoneDisconnected,
          },
        ]
      : []),
    ...micDevices.map((d) => ({
      value: d.id,
      label: d.name,
    })),
  ];

  const selectedMicValue = selectedMicId ?? '';
  const selectedMicIndex = Math.max(
    0,
    micOptions.findIndex((opt) => opt.value === selectedMicValue),
  );

  const closeMicMenu = useCallback((restoreFocus = false) => {
    setMicMenuOpen(false);
    if (restoreFocus) {
      queueMicrotask(() => micTriggerRef.current?.focus());
    }
  }, []);

  const openMicMenu = useCallback(
    (initialIndex?: number) => {
      if (working) return;
      refreshMicrophones();
      const idx = initialIndex ?? selectedMicIndex;
      setMicActiveIndex(idx);
      setMicMenuOpen(true);
      queueMicrotask(() => micOptionRefs.current[idx]?.focus());
    },
    [working, selectedMicIndex, refreshMicrophones],
  );

  useEffect(() => {
    if (!micMenuOpen) return;

    function handlePointerDown(event: MouseEvent) {
      if (
        micMenuContainerRef.current &&
        !micMenuContainerRef.current.contains(event.target as Node)
      ) {
        setMicMenuOpen(false);
      }
    }

    function handleWindowBlur() {
      setMicMenuOpen(false);
    }

    document.addEventListener('mousedown', handlePointerDown);
    window.addEventListener('blur', handleWindowBlur);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      window.removeEventListener('blur', handleWindowBlur);
    };
  }, [micMenuOpen]);

  useEffect(() => {
    if (!working && !micMenuOpen && pendingMicTriggerFocusRef.current) {
      pendingMicTriggerFocusRef.current = false;
      micTriggerRef.current?.focus();
    }
  }, [working, micMenuOpen, selectedMicId]);

  function selectMicOption(value: string) {
    pendingMicTriggerFocusRef.current = true;
    closeMicMenu(false);
    if (value !== selectedMicValue) {
      void runChange(() => setMicrophoneDevice(value));
    }
  }

  function handleMicTriggerKeyDown(e: KeyboardEvent<HTMLButtonElement>) {
    if (working) return;
    if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      e.stopPropagation();
      openMicMenu(selectedMicIndex);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      e.stopPropagation();
      openMicMenu(micOptions.length - 1);
    }
  }

  function handleMicListboxKeyDown(e: KeyboardEvent<HTMLDivElement>) {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      closeMicMenu(true);
      return;
    }
    if (e.key === 'Tab') {
      closeMicMenu(false);
      return;
    }
    if (
      e.key === 'ArrowDown' ||
      e.key === 'ArrowUp' ||
      e.key === 'Home' ||
      e.key === 'End'
    ) {
      e.preventDefault();
      e.stopPropagation();
      const count = micOptions.length;
      const next =
        e.key === 'Home'
          ? 0
          : e.key === 'End'
            ? count - 1
            : e.key === 'ArrowDown'
              ? (micActiveIndex + 1) % count
              : (micActiveIndex - 1 + count) % count;
      setMicActiveIndex(next);
      micOptionRefs.current[next]?.focus();
    }
  }

  return (
    <main
      className="launcher launcher-page-transition"
      aria-label={t.general.pageAria}
      onKeyDown={(e) => {
        if (
          e.key === 'Escape' &&
          !e.nativeEvent.isComposing &&
          e.keyCode !== 229 &&
          !working
        ) {
          e.preventDefault();
          if (langMenuOpen) {
            closeLangMenu(true);
          } else if (micMenuOpen) {
            closeMicMenu(true);
          } else if (recording) {
            stopRecording();
          } else {
            close();
          }
        }
      }}
    >
      <SettingsHeader
        activeTab="general"
        showRemotes={showRemotes}
        showServer={showServer}
        serverBadge={serverBadge}
        disabled={working}
        headingRef={headingRef}
        activeTabRef={tabRef}
        onSelectTab={onSelectTab}
        onClose={close}
      />

      <div className="remote-page-body">
        <div className="server-panel-stack">
          {error && (
            <p role="alert" className="server-banner server-banner-error">
              {error}
            </p>
          )}

          <section
            className="server-section"
            aria-labelledby={`${id}-language`}
          >
            <h2 id={`${id}-language`} className="server-section-title">
              {t.general.sectionLanguage}
            </h2>
            <div className="server-card general-card">
              <div className="general-setting-row">
                <div className="general-setting-copy">
                  <div className="server-service-title">
                    {t.general.languageTitle}
                  </div>
                  <div className="server-service-sub">
                    {isMac ? t.general.languageDescMac : t.general.languageDesc}
                  </div>
                </div>
                <div
                  ref={langMenuContainerRef}
                  className="general-language-select"
                >
                  <button
                    ref={langTriggerRef}
                    type="button"
                    role="combobox"
                    className="general-language-trigger"
                    aria-label={t.general.languageTitle}
                    aria-haspopup="listbox"
                    aria-expanded={langMenuOpen}
                    aria-controls={`${id}-language-listbox`}
                    disabled={working}
                    onClick={() => {
                      if (langMenuOpen) closeLangMenu(false);
                      else openLangMenu();
                    }}
                    onKeyDown={handleLangTriggerKeyDown}
                  >
                    <span className="general-language-value">
                      {preference === 'system' ? (
                        <>
                          <span>{t.general.languageSystem}</span>
                          <span className="general-language-value-detail">
                            · {resolvedSystemLabel}
                          </span>
                        </>
                      ) : (
                        <span>{nativeLanguageLabel(preference)}</span>
                      )}
                    </span>
                    <ChevronDown
                      className="general-language-chevron"
                      aria-hidden="true"
                      data-open={langMenuOpen}
                    />
                  </button>
                  {langMenuOpen && (
                    <div
                      id={`${id}-language-listbox`}
                      role="listbox"
                      className="general-language-menu"
                      aria-label={t.general.languageTitle}
                      onKeyDown={handleLangListboxKeyDown}
                    >
                      {languageOptions.map((opt, index) => {
                        const checked = preference === opt.value;
                        return (
                          <div key={opt.value}>
                            <button
                              ref={(el) => {
                                langOptionRefs.current[index] = el;
                              }}
                              type="button"
                              role="option"
                              aria-selected={checked}
                              className="general-language-option"
                              onMouseEnter={() => setLangActiveIndex(index)}
                              onClick={() => selectLanguageOption(opt.value)}
                            >
                              <span className="general-language-option-copy">
                                <span>{opt.label}</span>
                                {opt.detail && (
                                  <span className="general-language-option-detail">
                                    {opt.detail}
                                  </span>
                                )}
                              </span>
                              <span
                                className="general-language-option-check"
                                aria-hidden="true"
                              >
                                {checked && <Check size={14} />}
                              </span>
                            </button>
                            {opt.dividerAfter && (
                              <div
                                role="separator"
                                className="general-language-divider"
                              />
                            )}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              </div>
            </div>
          </section>

          {settingsGateway?.listMicrophones && (
            <section className="server-section" aria-labelledby={`${id}-audio`}>
              <h2 id={`${id}-audio`} className="server-section-title">
                {t.general.sectionAudio}
              </h2>
              <div className="server-card general-card">
                <div className="general-setting-row">
                  <div className="general-setting-copy">
                    <div className="server-service-title">
                      {t.general.microphoneTitle}
                    </div>
                    <div className="server-service-sub">
                      {t.general.microphoneDesc}
                    </div>
                  </div>
                  <div
                    ref={micMenuContainerRef}
                    className="general-language-select general-mic-select"
                  >
                    <button
                      ref={micTriggerRef}
                      type="button"
                      role="combobox"
                      className="general-language-trigger general-mic-trigger"
                      aria-label={t.general.microphoneTitle}
                      aria-haspopup="listbox"
                      aria-expanded={micMenuOpen}
                      aria-controls={`${id}-mic-listbox`}
                      disabled={working}
                      onClick={() => {
                        if (micMenuOpen) closeMicMenu(false);
                        else openMicMenu();
                      }}
                      onKeyDown={handleMicTriggerKeyDown}
                    >
                      <span
                        className="general-language-value general-mic-value"
                        title={
                          selectedMicId
                            ? (matchedSelectedMic?.name ??
                              t.general.microphoneDisconnected)
                            : defaultMicDevice
                              ? `${t.general.microphoneSystemDefault} · ${defaultMicDevice.name}`
                              : t.general.microphoneSystemDefault
                        }
                      >
                        {!selectedMicId ? (
                          <>
                            <span className="general-mic-primary">
                              {t.general.microphoneSystemDefault}
                            </span>
                            {defaultMicDevice ? (
                              <span className="general-language-value-detail general-mic-detail">
                                · {defaultMicDevice.name}
                              </span>
                            ) : micLoaded ? (
                              <span className="general-language-value-detail general-mic-detail">
                                · {t.general.microphoneNoDevice}
                              </span>
                            ) : null}
                          </>
                        ) : (
                          <span className="general-mic-primary">
                            {matchedSelectedMic?.name ??
                              t.general.microphoneDisconnected}
                          </span>
                        )}
                      </span>
                      <ChevronDown
                        className="general-language-chevron"
                        aria-hidden="true"
                        data-open={micMenuOpen}
                      />
                    </button>
                    {micMenuOpen && (
                      <div
                        id={`${id}-mic-listbox`}
                        role="listbox"
                        className="general-language-menu general-mic-menu"
                        aria-label={t.general.microphoneTitle}
                        onKeyDown={handleMicListboxKeyDown}
                      >
                        {micOptions.map((opt, index) => {
                          const checked = selectedMicValue === opt.value;
                          return (
                            <div key={opt.value || '__default__'}>
                              <button
                                ref={(el) => {
                                  micOptionRefs.current[index] = el;
                                }}
                                type="button"
                                role="option"
                                aria-selected={checked}
                                className="general-language-option"
                                onMouseEnter={() => setMicActiveIndex(index)}
                                onClick={() => selectMicOption(opt.value)}
                              >
                                <span
                                  className="general-language-option-copy general-mic-option-copy"
                                  title={
                                    opt.detail
                                      ? `${opt.label} (${opt.detail})`
                                      : opt.label
                                  }
                                >
                                  <span className="general-mic-option-label">
                                    {opt.label}
                                  </span>
                                  {opt.detail && (
                                    <span className="general-language-option-detail general-mic-option-detail">
                                      {opt.detail}
                                    </span>
                                  )}
                                </span>
                                <span
                                  className="general-language-option-check"
                                  aria-hidden="true"
                                >
                                  {checked && <Check size={14} />}
                                </span>
                              </button>
                              {opt.dividerAfter && (
                                <div
                                  role="separator"
                                  className="general-language-divider"
                                />
                              )}
                            </div>
                          );
                        })}
                      </div>
                    )}
                  </div>
                </div>
              </div>
            </section>
          )}

          {showAutostart && (
            <section
              className="server-section"
              aria-labelledby={`${id}-startup`}
            >
              <h2 id={`${id}-startup`} className="server-section-title">
                {t.general.sectionStartup}
              </h2>
              <div className="server-card general-card">
                <label className="server-check general-autostart-check">
                  <input
                    type="checkbox"
                    checked={Boolean(settings?.autostart)}
                    disabled={working}
                    onChange={(e) =>
                      void runChange(() => setAutostart(e.target.checked))
                    }
                  />
                  <span>
                    <span className="general-check-title">
                      {isMac
                        ? t.general.autostartLabelMac
                        : t.general.autostartLabel}
                    </span>
                    <span className="general-check-sub">
                      {isMac
                        ? t.general.autostartDescMac
                        : t.general.autostartDesc}
                    </span>
                  </span>
                </label>
              </div>
            </section>
          )}

          <section
            className="server-section"
            aria-labelledby={`${id}-shortcuts`}
          >
            <h2 id={`${id}-shortcuts`} className="server-section-title">
              {t.general.sectionShortcuts}
            </h2>
            <div className="server-card general-shortcuts">
              <div className="general-shortcut-row">
                <div className="general-shortcut-copy">
                  <div className="general-shortcut-title">
                    {t.general.shortcutOpenLauncher}
                  </div>
                  <div
                    className="general-shortcut-sub"
                    role={shortcutError ? 'alert' : undefined}
                    data-error={Boolean(shortcutError)}
                    data-recording={recording && !shortcutError}
                  >
                    {shortcutError
                      ? shortcutError
                      : recording
                        ? isMac
                          ? t.general.shortcutRecordHintMac
                          : t.general.shortcutRecordHint
                        : t.general.shortcutOpenLauncherSub}
                  </div>
                </div>
                <div className="general-shortcut-controls">
                  <button
                    ref={recorderRef}
                    type="button"
                    className="general-shortcut-recorder"
                    aria-label={t.general.shortcutEditAria}
                    aria-pressed={recording}
                    data-recording={recording}
                    disabled={working}
                    onClick={() => {
                      if (recording) stopRecording();
                      else startRecording();
                    }}
                    onBlur={() => {
                      if (recording) stopRecording();
                    }}
                    onKeyDown={handleRecorderKeyDown}
                  >
                    {recording ? (
                      <span className="general-shortcut-recording">
                        {t.general.shortcutRecording}
                      </span>
                    ) : shortcutParts.length > 0 ? (
                      <span className="launcher-keys">
                        {shortcutParts.map((part) => (
                          <kbd key={part}>
                            {formatShortcutPart(part, isMac)}
                          </kbd>
                        ))}
                      </span>
                    ) : (
                      <span className="general-shortcut-disabled">
                        {t.general.shortcutDisabled}
                      </span>
                    )}
                  </button>
                  {!recording && currentShortcut && (
                    <button
                      type="button"
                      className="general-shortcut-action"
                      disabled={working}
                      onClick={() => {
                        setShortcutError('');
                        void runChange(() => setLauncherShortcut(''));
                      }}
                    >
                      {t.general.shortcutDisable}
                    </button>
                  )}
                  {!recording &&
                    currentShortcut !== DEFAULT_LAUNCHER_SHORTCUT && (
                      <button
                        type="button"
                        className="general-shortcut-action"
                        disabled={working}
                        onClick={() => {
                          setShortcutError('');
                          void runChange(() =>
                            setLauncherShortcut(DEFAULT_LAUNCHER_SHORTCUT),
                          );
                        }}
                      >
                        {t.general.shortcutReset}
                      </button>
                    )}
                </div>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutOpenSettings}</span>
                <span className="launcher-keys">
                  <kbd>{modifier}</kbd>
                  <kbd>,</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutWindowActions}</span>
                <span className="launcher-keys">
                  <kbd>{modifier}</kbd>
                  <kbd>K</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutDismiss}</span>
                <span className="launcher-keys">
                  <kbd>Esc</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutSwitchDesktop}</span>
                <span className="launcher-keys">
                  {isMac ? (
                    <>
                      <kbd>⌃</kbd>
                      <kbd>← / →</kbd>
                    </>
                  ) : (
                    <>
                      <kbd>Win</kbd>
                      <kbd>Ctrl</kbd>
                      <kbd>← / →</kbd>
                    </>
                  )}
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutDesktopBar}</span>
                <span className="launcher-keys">
                  <kbd>Ctrl</kbd>
                  <kbd>Alt</kbd>
                  <kbd>Home</kbd>
                  <kbd>Pause</kbd>
                </span>
              </div>
            </div>
          </section>

          {settings?.buildId && (
            <section className="server-section" aria-labelledby={`${id}-about`}>
              <h2 id={`${id}-about`} className="server-section-title">
                {t.general.sectionAbout}
              </h2>
              <div className="server-card general-shortcuts">
                <div className="general-kv-row">
                  <span>{t.general.versionLabel}</span>
                  <code className="general-build-code">{settings.buildId}</code>
                </div>
              </div>
            </section>
          )}
        </div>
      </div>
    </main>
  );
}
