import { Component, StrictMode, type ErrorInfo, type ReactNode } from 'react';
import { createRoot } from 'react-dom/client';
import { isTauri } from '@tauri-apps/api/core';
import { App } from './app';
import { BrowserGateway } from './adapters/browser';
import { DesktopGateway } from './adapters/desktop';
import {
  ShowcaseGateway,
  applyShowcaseDocumentAttributes,
  isShowcaseMode,
  parseShowcaseOptions,
} from './demo/showcase';
import { MESSAGES, resolveBrowserLocale } from './i18n/messages';
import { DirectoryStore } from './state/directory';
import './styles.css';

class ErrorBoundary extends Component<
  { children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('Workspace render failed', error, info.componentStack);
  }
  render() {
    if (!this.state.failed) return this.props.children;
    const t = MESSAGES[resolveBrowserLocale()];
    return (
      <div className="boot-state">
        <h1>{t.app.errorBoundaryTitle}</h1>
        <p>{t.app.errorBoundaryBody}</p>
        <button className="button primary" onClick={() => location.reload()}>
          {t.app.reload}
        </button>
      </div>
    );
  }
}

function createGateway() {
  if (isTauri()) {
    const ua = navigator.platform || navigator.userAgent;
    if (/Mac|iPhone|iPad/i.test(ua)) {
      document.documentElement.dataset.platform = 'macos';
    } else if (/Win/i.test(ua)) {
      document.documentElement.dataset.platform = 'windows';
    }
    return new DesktopGateway();
  }
  if (isShowcaseMode()) {
    const options = parseShowcaseOptions();
    applyShowcaseDocumentAttributes(options);
    return new ShowcaseGateway(options);
  }
  return new BrowserGateway();
}

const store = new DirectoryStore(createGateway());
createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <App store={store} />
    </ErrorBoundary>
  </StrictMode>,
);
