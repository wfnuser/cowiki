import { useEffect, useMemo, useRef, useState } from 'react';
import { Maximize, Minimize } from 'lucide-react';
import { C } from '../lib/design';
import { sandboxedHtmlDocument } from '../lib/html-view';
import { useI18n } from '../lib/I18nContext';
import { isDesktopClient } from '../runtime';
import { Button } from './ui/button';

/** Keep the sandbox mounted while presenting: moving it to a portal reloads the slides. */
export function HtmlPreview({ source, title, height }: { source: string; title: string; height?: number }) {
  const { t } = useI18n();
  const html = useMemo(() => sandboxedHtmlDocument(source), [source]);
  const stage = useRef<HTMLDivElement>(null);
  const frame = useRef<HTMLIFrameElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const [presenting, setPresenting] = useState(false);

  useEffect(() => {
    if (!presenting || !isDesktopClient()) return;
    // Use the desktop window, not the untrusted frame, to enter system fullscreen.
    // Older shells can still present within the entire client area.
    let cancelled = false;
    const ownedWindow = import('@tauri-apps/api/window').then(async ({ getCurrentWindow }) => {
      const win = getCurrentWindow();
      if (await win.isFullscreen() || cancelled) return;
      await win.setFullscreen(true);
      return win;
    }).catch(() => undefined);
    return () => {
      cancelled = true;
      void ownedWindow.then(win => win?.setFullscreen(false)).catch(() => {});
    };
  }, [presenting]);

  useEffect(() => {
    if (!presenting) return;
    const target = stage.current!;
    const preview = frame.current!;
    const button = toggle.current;
    const stop = () => setPresenting(false);
    const onChange = () => { if (document.fullscreenElement !== target) stop(); };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        stop();
      }
    };
    const onMessage = (event: MessageEvent) => {
      if (event.source === preview.contentWindow && event.data === 'cowiki:html:escape') stop();
    };
    document.addEventListener('fullscreenchange', onChange);
    window.addEventListener('keydown', onKey, true);
    window.addEventListener('message', onMessage);
    preview.focus();
    preview.contentWindow?.postMessage('cowiki:html:focus', '*');

    return () => {
      document.removeEventListener('fullscreenchange', onChange);
      window.removeEventListener('keydown', onKey, true);
      window.removeEventListener('message', onMessage);
      if (document.fullscreenElement === target) void document.exitFullscreen().catch(() => {});
      button?.focus({ preventScroll: true });
    };
  }, [presenting]);

  function onToggle() {
    if (!presenting && !isDesktopClient() && document.fullscreenEnabled) {
      // If the embedding page denies fullscreen, the preview still fills the viewport.
      void stage.current?.requestFullscreen?.().catch(() => {});
    }
    setPresenting(!presenting);
  }

  const label = presenting ? t('Exit fullscreen') : t('Enter fullscreen');
  return (
    <div style={{ position: 'relative', flex: height ? undefined : 1, minHeight: 0, height }}>
      <div ref={stage} style={{
        position: presenting ? 'fixed' : 'absolute', inset: 0,
        zIndex: presenting ? 1000 : undefined, background: C.panel,
      }}>
        <iframe ref={frame} title={title} sandbox="allow-scripts" referrerPolicy="no-referrer"
          srcDoc={html} style={{ width: '100%', height: '100%', display: 'block', border: 0 }} />
        <Button ref={toggle} type="button" variant="outline" size="icon-sm"
          className="absolute top-3 right-3 cursor-pointer bg-panel text-text-secondary shadow-sm opacity-80 hover:opacity-100 focus-visible:opacity-100"
          title={label} aria-label={label} onClick={onToggle}>
          {presenting ? <Minimize /> : <Maximize />}
        </Button>
      </div>
    </div>
  );
}
