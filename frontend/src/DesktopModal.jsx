// The desktop viewer: the session's screen, watched through noVNC.
//
// Each session owns its screen, and there is one way it is produced: the harness's own in-process
// X server, which serves RFB itself on `/ws/vnc?session_id=…`. noVNC is a browser VNC client that
// speaks only WebSocket, and the server on the other end speaks RFB on a byte stream — the two are
// pumped together in the harness, with no bridge, no socket and no external program in the path.
//
// This modal is deliberately independent of the agent loop: it opens a viewer, it closes
// a viewer, and nothing else in the app notices. The screen belongs to the operator.
//
// The viewer opens **view-only**: watching someone else's screen should not let a stray
// click or keystroke change it, and the operator has to opt in (the bar's toggle) before
// the mouse and keyboard reach the desktop.
//
// noVNC is imported **lazily** (only when the modal is actually opened), so the bundle
// cost of a feature most deployments never use is paid on demand.

import { useCallback, useEffect, useRef, useState } from 'react';

/// What the modal shows over the screen while it connects (and if it cannot). The screen
/// itself is black, so "waiting", "failed" and "an empty desktop" would otherwise look
/// exactly the same.
const STATE_TEXT = {
  connecting: 'Connecting to the desktop…',
  connected: 'Connected',
  disconnected: 'Disconnected from the desktop',
  failed: 'Could not connect to the desktop',
};

/// How many times a dropped viewer reconnects on its own before asking the operator. A
/// click can easily race the desktop's start (the harness brings it up in the background),
/// and a transient drop should heal itself rather than leave a black rectangle.
const AUTO_RETRIES = 2;
const RETRY_DELAY_MS = 2000;
/// How long to keep saying "waiting for the first frame" before accepting that the
/// desktop is simply empty (which is black too).
const FIRST_FRAME_WATCH_MS = 2500;

export default function DesktopModal({ client, sessionId = '', onClose }) {
  const screenRef = useRef(null);
  const rfbRef = useRef(null);
  const [state, setState] = useState('connecting');
  const [error, setError] = useState(null);
  // Bumped by "Reconnect": the effect below tears the old viewer down and opens a new
  // one. Without it a viewer that failed once (the desktop was still starting, the
  // harness restarted, the bridge dropped) stayed dead until the modal was closed and
  // reopened by hand.
  const [attempt, setAttempt] = useState(0);
  // Connected, but the first framebuffer has not painted yet. The screen is black for
  // that moment (and stays black if the desktop is genuinely empty), which is exactly
  // what "it doesn't work" looks like — so say which one it is.
  const [waiting, setWaiting] = useState(false);
  // Full-bleed: the screen fills the browser region and only the top bar is left, which is
  // where the control to restore the interface lives.
  const [maximized, setMaximized] = useState(false);
  // Whether the mouse and keyboard reach the desktop. Off by default: the viewer is a
  // window onto someone else's screen, and looking at it must not change it. The ref
  // mirrors it for the connect effect, which must not re-run (and reconnect) on a toggle.
  const [controls, setControls] = useState(false);
  const controlsRef = useRef(false);
  const frameWatcher = useRef(null);

  // Watch for the first painted frame, then stop. Bounded: an empty desktop never paints.
  const watchForFirstFrame = useCallback(() => {
    setWaiting(true);
    const started = Date.now();
    if (frameWatcher.current) clearInterval(frameWatcher.current);
    frameWatcher.current = setInterval(() => {
      const canvas = screenRef.current?.querySelector('canvas');
      let painted = false;
      if (canvas && canvas.width && canvas.height) {
        try {
          const copy = document.createElement('canvas');
          copy.width = canvas.width;
          copy.height = canvas.height;
          const context = copy.getContext('2d');
          context.drawImage(canvas, 0, 0);
          const data = context.getImageData(0, 0, copy.width, copy.height).data;
          for (let i = 0; i < data.length; i += 4) {
            if (data[i] + data[i + 1] + data[i + 2] > 60) {
              painted = true;
              break;
            }
          }
        } catch {
          // An unreadable canvas is not a reason to keep claiming there is no frame.
          painted = true;
        }
      }
      if (painted || Date.now() - started > FIRST_FRAME_WATCH_MS) {
        clearInterval(frameWatcher.current);
        frameWatcher.current = null;
        setWaiting(false);
      }
    }, 150);
  }, []);

  // Opening the viewer: connect noVNC to the bridge, and tear it down on close.
  useEffect(() => {
    let rfb = null;
    let cancelled = false;
    let retry = null;

    (async () => {
      try {
        // The package's `exports` maps the bare specifier to `core/rfb.js` (its only
        // entry point): a deep path is not importable.
        const module = await import('@novnc/novnc');
        if (cancelled || !screenRef.current) return;
        const RFB = module.default;
        const url = client?.desktopSocketUrl?.(sessionId) ?? '';
        rfb = new RFB(screenRef.current, url);
        rfbRef.current = rfb;
        // Fit the remote screen into the modal instead of scrolling it.
        rfb.scaleViewport = true;
        // …and take no input until the operator asks for it. Set before the handshake
        // completes, so not one click can slip through in the meantime.
        rfb.viewOnly = !controlsRef.current;
        rfb.addEventListener('connect', () => {
          setState('connected');
          setError(null);
          // The framebuffer arrives a moment after the handshake: watch for it.
          watchForFirstFrame();
        });
        rfb.addEventListener('disconnect', (event) => {
          // A clean close is a disconnect; a refused handshake carries a detail.
          setState('disconnected');
          if (event?.detail?.reason) setError(event.detail.reason);
          if (!cancelled && attempt < AUTO_RETRIES) {
            retry = setTimeout(() => setAttempt((previous) => previous + 1), RETRY_DELAY_MS);
          }
        });
        rfb.addEventListener('securityfailure', (event) => {
          setState('failed');
          setError(event?.detail?.reason ?? 'the VNC handshake failed');
        });
      } catch (err) {
        if (!cancelled) {
          setState('failed');
          setError(err?.message ?? String(err));
        }
      }
    })();

    return () => {
      cancelled = true;
      if (retry) clearTimeout(retry);
      if (frameWatcher.current) {
        clearInterval(frameWatcher.current);
        frameWatcher.current = null;
      }
      try {
        rfb?.disconnect();
      } catch {
        /* already gone */
      }
      if (rfbRef.current === rfb) rfbRef.current = null;
    };
  }, [client, attempt, watchForFirstFrame]);

  // Hand the mouse and keyboard over (or take them back). noVNC's `viewOnly` is the whole
  // mechanism: while it is set, pointer and key events never leave the page. Toggling does
  // not reconnect — the viewer keeps the framebuffer it has and only starts (or stops)
  // forwarding input.
  useEffect(() => {
    controlsRef.current = controls;
    if (rfbRef.current) rfbRef.current.viewOnly = !controls;
  }, [controls]);

  // Escape closes, like every other modal in the app — except in the maximized view, where
  // it restores the windowed one (that is the way back to the rest of the interface). Once
  // the controls are handed over the keyboard is the *desktop's*, so Escape is no longer
  // the app's shortcut (and noVNC stops it before it would reach this listener anyway); the
  // bar's Restore and × stay the way out. The default — view-only — always keeps it.
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== 'Escape' || controls) return;
      if (maximized) setMaximized(false);
      else onClose?.();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [controls, onClose, maximized]);

  const desktop = client?.getDesktop?.(sessionId) ?? null;

  return (
    <div className="modal-overlay modal-overlay--desktop" role="dialog" aria-modal="true" aria-label="Desktop">
      <div className="desktop__scrim" onClick={onClose} aria-hidden="true" />
      <div className={`modal modal--desktop${maximized ? ' modal--desktop--maximized' : ''}`}>
        <header className="modal__header">
          <h2 className="modal__title">Desktop</h2>
          <span className="desktop__status" aria-live="polite">
            {desktop?.display ? `${desktop.display} · ` : ''}
            {STATE_TEXT[state] ?? state}
            {waiting ? ' · waiting for the first frame…' : ''}
          </span>
          {state !== 'connected' ? (
            <button
              type="button"
              className="confirm__cancel"
              onClick={() => {
                setError(null);
                setState('connecting');
                setAttempt((previous) => previous + 1);
              }}
            >
              Reconnect
            </button>
          ) : null}
          {/* The way in and out of interactive control. Off by default: the viewer is
              something to watch, not to type into. */}
          <button
            type="button"
            className={`desktop__controls${controls ? ' desktop__controls--on' : ''}`}
            aria-pressed={controls}
            aria-label={controls ? 'Disable mouse and keyboard control' : 'Enable mouse and keyboard control'}
            title={
              controls
                ? 'The mouse and keyboard reach the desktop. Click to go back to view-only.'
                : 'View only — the mouse and keyboard do not reach the desktop. Click to take control.'
            }
            onClick={() => setControls((value) => !value)}
          >
            {controls ? 'Controls on' : 'View only'}
          </button>
          {/* The way out of the maximized view, and back into it. */}
          <button
            type="button"
            className="desktop__maximize"
            aria-pressed={maximized}
            aria-label={maximized ? 'Restore the desktop view' : 'Maximize the desktop view'}
            title={
              maximized
                ? controls
                  ? 'Back to the windowed view'
                  : 'Back to the windowed view (Esc)'
                : controls
                  ? 'Fill the browser window'
                  : 'Fill the browser window (Esc restores)'
            }
            onClick={() => setMaximized((value) => !value)}
          >
            {maximized ? 'Restore' : 'Maximize'}
          </button>
          <button type="button" className="modal__close" onClick={onClose} aria-label="Close desktop">
            ×
          </button>
        </header>
        <div className="modal__body desktop__body">
          {/* noVNC renders the remote framebuffer into this element. The overlay is a
              sibling, not a child: noVNC owns that element's contents. */}
          <div className="desktop__frame">
            <div className="desktop__screen" ref={screenRef} data-state={state} />
            {state !== 'connected' ? (
              <div className="desktop__overlay" role="status">
                <p className="desktop__overlay-state">{STATE_TEXT[state] ?? state}</p>
                {error ? <p className="desktop__overlay-error">{error}</p> : null}
              </div>
            ) : null}
          </div>
          {error ? (
            <p className="modal__error" role="alert">
              {error}
            </p>
          ) : null}
        </div>
        {/* Maximized keeps only the top bar: the footer is what it hides. */}
        {!maximized ? (
          <footer className="modal__footer">
            <span className="desktop__hint">
              {!desktop?.running
                ? 'the desktop view is not running'
                : `in-process · no VNC socket · ${desktop.geometry}`}
            </span>
            <button type="button" className="confirm__accept" onClick={onClose}>
              Close
            </button>
          </footer>
        ) : null}
      </div>
    </div>
  );
}
