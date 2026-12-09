// The selected machine's screen: noVNC over the relay, and the little state machine it reports.
//
// It is a hook of its own because it is the one thing in the manager that owns the viewer — the
// socket, the RFB instance and the canvas it paints into — and everything the JSX around it does is
// read what the viewer says: whether it is connecting, live or gone, why it is gone, and the guest's
// own framebuffer shape, so the dialog can be as wide as the screen it is showing.
//
// The viewer is handed the **socket** rather than a URL so the same pane can ask the relay for
// control (`specs/qemu-vms-specs.md` §6.2), and it starts view-only: the operator's *Controls on*
// toggle is the only thing that ever tells the relay to accept input.

import { useEffect, useRef, useState } from 'react';

/// The screen of the selected machine, when it is a graphical one and the Screen pane is showing:
/// noVNC over the relay, handed the socket rather than a URL so the same pane can ask for control
/// (`§6.2`). Selecting another machine, closing the pane, stopping the machine — or switching the
/// dialog to its create form, which unmounts the pane — tears it down.
///
/// `paneShown` carries the *run* half of the dialog, and deliberately so: the surface element the
/// viewer paints into only exists there, so a viewer left alive across the switch would still be
/// attached to a detached node and would never paint again when the operator switched back (the
/// effect would not even re-run, its other dependencies being unchanged) — the reported "the screen
/// goes black and only re-opening the modal brings it back".
///
/// `selected` is the whole machine so the caller does not have to spell out the three fields this
/// reads; only their values (id, display, state) are dependencies, never the object's identity — the
/// list is re-read on every poll and a new object for the same machine must not reconnect the viewer.
export function useVmScreen({ client, sessionId, selected, paneShown, controls }) {
  const [screenState, setScreenState] = useState('idle');
  // The guest's framebuffer shape (width ÷ height), when the viewer has seen one: the dialog is as wide
  // as the screen it is showing, so a 1280×800 guest gets a wider dialog than a 1024×768 one and a
  // portrait guest does not get a letterboxed strip. `0` is "not known yet", which the stylesheet reads
  // as square — the floor the operator asked for.
  const [screenRatio, setScreenRatio] = useState(0);
  const [screenError, setScreenError] = useState('');
  const screenSocketRef = useRef(null);
  const screenRef = useRef(null);
  const rfbRef = useRef(null);

  // The controls flag as the *screen effect* must read it. The effect deliberately does not depend on
  // `controls` (toggling must not rebuild the viewer), so a ref is how the connect handler sees the
  // operator's current choice rather than the one from when the pane opened — the desktop viewer keeps
  // the same ref for the same reason.
  const controlsRef = useRef(false);
  useEffect(() => {
    controlsRef.current = controls;
  }, [controls]);

  /// Tell the relay what this viewer may do. Every new screen connection starts **view-only** on the
  /// harness's side (the relay's control watcher is born `false`), so this goes out on connect as well
  /// as on every toggle — otherwise a pane opened while the controls are already on would silently
  /// drop every keystroke and click (`§6.2`).
  const tellRelayControl = (allowed) => {
    try {
      screenSocketRef.current?.send?.(JSON.stringify({ control: allowed }));
    } catch {
      /* a socket that is gone: the next connection starts view-only again */
    }
  };

  /// Hand the keyboard to noVNC: it sends a key only while its **canvas** has focus, and the key
  /// listeners live on that canvas — not on the surface around it.
  ///
  /// noVNC has no `focus()` of its own (its canvas is focusable with `tabindex="-1"` and it focuses
  /// itself on mousedown), so the canvas is what gets the focus here. Without this, taking control with
  /// the *Controls on* button left the focus on the button: the operator had to know to click the screen
  /// before typing anything, which is half of "I enable controls and I cannot type".
  const focusScreen = () => {
    try {
      const canvas = screenRef.current?.querySelector?.('canvas');
      if (canvas?.focus) {
        canvas.focus();
        return;
      }
      rfbRef.current?.focus?.();
    } catch {
      /* a pane that is not there, or an older noVNC: the operator can still click the screen */
    }
  };

  useEffect(() => {
    const graphical = selected?.display === 'vnc';
    if (!paneShown || !graphical || selected?.state !== 'running') {
      setScreenState('idle');
      setScreenError('');
      return undefined;
    }
    let cancelled = false;
    let socket = null;
    let rfb = null;
    let framebuffer = null;
    setScreenState('connecting');
    setScreenError('');
    (async () => {
      try {
        // The package's `exports` maps the bare specifier to its one entry point, exactly as the
        // desktop viewer imports it.
        const module = await import('@novnc/novnc');
        if (cancelled || !screenRef.current) return;
        const RFB = module.default;
        socket = client?.openVmScreenSocket?.(sessionId, selected.id) ?? null;
        if (!socket) throw new Error('this browser cannot open a websocket to the machine’s screen');
        screenSocketRef.current = socket;
        rfb = new RFB(screenRef.current, socket);
        rfbRef.current = rfb;
        // Fit the guest's screen into the pane instead of scrolling it.
        rfb.scaleViewport = true;
        // **The guest's own shape**, so the dialog can be as wide as the screen it is showing instead
        // of a fixed 80% of the window (`§3.6`): noVNC writes the framebuffer's dimensions onto the
        // canvas it creates, and this watches them — they arrive with the first update and change when
        // the guest changes its mode. Without `ResizeObserver` (a test environment) the dialog keeps
        // its square floor, which is the same layout with nothing to fit yet.
        const canvas = screenRef.current.querySelector('canvas');
        if (typeof ResizeObserver === 'function' && canvas) {
          framebuffer = new ResizeObserver(() => {
            const ratio = canvas.height > 0 ? canvas.width / canvas.height : 0;
            if (cancelled || !(ratio > 0)) return;
            setScreenRatio(ratio);
          });
          framebuffer.observe(canvas);
        }
        // No input until the operator asks, set before the handshake completes — and the harness
        // enforces the same thing on its side, so this is a courtesy, not the gate.
        rfb.viewOnly = !controlsRef.current;
        rfb.addEventListener('connect', () => {
          if (cancelled) return;
          setScreenState('connected');
          // **Every** connection starts view-only on the relay's side (its control watcher is born
          // `false`), so the operator's *current* choice is asserted here. Without this, a pane opened
          // while the controls are already on shows a live screen, sends keys and clicks, and has every
          // one of them dropped: the toggle is the only thing that ever told the relay, and it is not
          // touched when the pane is opened or re-opened.
          tellRelayControl(controlsRef.current);
          if (controlsRef.current) focusScreen();
        });
        rfb.addEventListener('disconnect', (event) => {
          if (cancelled) return;
          setScreenState('error');
          setScreenError(event?.detail?.reason ?? 'the machine’s screen disconnected');
        });
      } catch (err) {
        if (!cancelled) {
          setScreenState('error');
          setScreenError(String(err?.message ?? err));
        }
      }
    })();
    return () => {
      cancelled = true;
      framebuffer?.disconnect();
      try {
        rfb?.disconnect?.();
      } catch {
        /* already gone */
      }
      try {
        socket?.close?.();
      } catch {
        /* already gone */
      }
      rfbRef.current = null;
      screenSocketRef.current = null;
    };
    // `controls` is read for the *initial* view-only state only: changing it while connected goes
    // to `applyControls`, which does not need a new connection.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client, sessionId, selected?.id, selected?.display, selected?.state, paneShown]);

  /// Watch, or drive. The relay decides what a viewer may send, so taking control is a message to it
  /// (`{"control":true}`) as well as a flag noVNC honours. The caller owns the flag itself — this is
  /// the half that reaches the wire, and it is only meaningful while the screen pane is the one on
  /// show.
  const applyControls = (allowed) => {
    if (!paneShown || !rfbRef.current) return;
    rfbRef.current.viewOnly = !allowed;
    tellRelayControl(allowed);
    // noVNC sends a key only while its canvas has focus, and the click that took control landed on
    // the toggle rather than on the screen: hand the keyboard over instead of waiting for a second
    // click on the guest's screen.
    if (allowed) focusScreen();
  };

  return { screenRef, screenState, screenError, screenRatio, focusScreen, applyControls };
}
