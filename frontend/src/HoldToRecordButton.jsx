/** Hold-to-record audio for the composer.
 *
 *  Pressing the button starts a MediaRecorder; releasing it stops the recorder, builds the Blob,
 *  and hands it to `onAudio` (the Chat sends it through the harness). The button is red while the
 *  pointer is held and returns to its normal look the moment it is released.
 */

import { useEffect, useRef, useState } from 'react';

const PREFERRED_TYPES = ['audio/webm;codecs=opus', 'audio/webm', 'audio/ogg;codecs=opus', 'audio/mp4'];

export default function HoldToRecordButton({ onAudio, onError, disabled = false }) {
  const [recording, setRecording] = useState(false);
  const [transcribing, setTranscribing] = useState(false);
  const held = useRef(false);
  const mounted = useRef(true);
  const recorder = useRef(null);
  const stream = useRef(null);
  const chunks = useRef([]);

  const releaseStream = () => {
    const current = stream.current;
    stream.current = null;
    current?.getTracks?.().forEach((track) => {
      try {
        track.stop();
      } catch {
        // A browser may already have torn the track down.
      }
    });
  };

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      held.current = false;
      const current = recorder.current;
      recorder.current = null;
      if (current && current.state !== 'inactive') {
        try {
          current.stop();
        } catch {
          // The recorder is already gone.
        }
      }
      releaseStream();
    };
  }, []);

  const release = () => {
    if (!held.current) return;
    held.current = false;
    setRecording(false);
    const current = recorder.current;
    if (current && current.state !== 'inactive') {
      try {
        current.stop();
      } catch {
        recorder.current = null;
        releaseStream();
      }
    } else if (!current) {
      // The permission prompt or getUserMedia was still pending: its resolution will see
      // `held` false and stop the stream without starting a recorder.
      releaseStream();
    }
  };

  const start = async () => {
    if (held.current || disabled || transcribing) return;
    held.current = true;
    setRecording(true);
    onError?.('');
    try {
      if (!navigator.mediaDevices?.getUserMedia) {
        throw new Error('Audio recording is not supported by this browser.');
      }
      if (typeof MediaRecorder === 'undefined') {
        throw new Error('Audio recording is not supported by this browser.');
      }
      const media = await navigator.mediaDevices.getUserMedia({ audio: true });
      if (!held.current || !mounted.current) {
        media.getTracks().forEach((track) => {
          try {
            track.stop();
          } catch {
            // Ignore a track the browser already ended.
          }
        });
        return;
      }
      stream.current = media;
      const mimeType = PREFERRED_TYPES.find((type) => MediaRecorder.isTypeSupported?.(type));
      const next = mimeType ? new MediaRecorder(media, { mimeType }) : new MediaRecorder(media);
      recorder.current = next;
      chunks.current = [];
      next.ondataavailable = (event) => {
        if (event.data && event.data.size > 0) chunks.current.push(event.data);
      };
      next.onerror = () => {
        if (!mounted.current) return;
        held.current = false;
        recorder.current = null;
        releaseStream();
        setRecording(false);
        onError?.('The audio recorder failed.');
      };
      next.onstop = async () => {
        const type = next.mimeType || mimeType || 'audio/webm';
        const blob = new Blob(chunks.current, { type });
        chunks.current = [];
        recorder.current = null;
        releaseStream();
        if (!mounted.current) return;
        setRecording(false);
        if (!blob.size) return;
        setTranscribing(true);
        try {
          await onAudio(blob);
        } catch (error) {
          if (mounted.current) onError?.(error?.message || 'Could not transcribe the recording.');
        } finally {
          if (mounted.current) setTranscribing(false);
        }
      };
      next.start();
    } catch (error) {
      held.current = false;
      if (mounted.current) {
        setRecording(false);
        onError?.(error?.message || 'Could not start recording.');
      }
      releaseStream();
    }
  };

  const label = transcribing ? 'Transcribing…' : recording ? 'Recording — release to stop' : 'Hold to record audio';
  return (
    <button
      type="button"
      className={`chat__mic${recording ? ' chat__mic--recording' : ''}`}
      disabled={disabled || transcribing}
      aria-label={label}
      aria-pressed={recording}
      title={label}
      onPointerDown={(event) => {
        event.preventDefault();
        try {
          event.currentTarget.setPointerCapture?.(event.pointerId);
        } catch {
          // Pointer capture is a nicety for releasing outside the button; it is not required.
        }
        start();
      }}
      onPointerUp={release}
      onPointerCancel={release}
      onLostPointerCapture={release}
    >
      {recording ? '●' : transcribing ? '…' : '🎤'}
    </button>
  );
}
