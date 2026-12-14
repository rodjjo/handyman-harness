// Audio transcription: the settings tab's switch/URL, the client plumbing, and the composer's
// hold-to-record control. The recording APIs are mocked at the browser boundary; everything above
// them (pointer hold, red state, blob, proxy call, draft fill) is the real code.

import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/react';
import ModelSettingsModal from '../src/ModelSettingsModal.jsx';
import Chat from '../src/Chat.jsx';
import { HarnessClient } from '../src/client.js';

const noopWebSocket = class {
  constructor() {
    this.readyState = 0;
  }
  send() {}
  close() {}
};

afterEach(cleanup);

const SETTINGS = { status: 'ok', enabled: true, url: 'http://127.0.0.1:1929' };

function settingsClient(overrides = {}) {
  return {
    getProviders: () => [],
    loadProviders: async () => [],
    getModelSetting: () => null,
    getTranscriberSettings: () => ({ enabled: SETTINGS.enabled, url: SETTINGS.url }),
    loadTranscriberSettings: vi.fn(async () => SETTINGS),
    saveTranscriberSettings: vi.fn(async ({ enabled, url }) => ({ status: 'ok', enabled, url })),
    ...overrides,
  };
}

describe('settings modal — transcriber tab', () => {
  it('loads the URL and the enabled switch, and saves a disabled setting', async () => {
    const client = settingsClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Transcriber' }));

    const url = await screen.findByLabelText('Transcriber server URL');
    await waitFor(() => expect(url.value).toBe('http://127.0.0.1:1929'));
    const enabled = screen.getByLabelText('Enable audio transcription');
    expect(enabled).toBeChecked();

    fireEvent.click(enabled);
    fireEvent.change(url, { target: { value: 'http://127.0.0.1:1930' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save transcriber' }));

    await waitFor(() =>
      expect(client.saveTranscriberSettings).toHaveBeenCalledWith({
        enabled: false,
        url: 'http://127.0.0.1:1930',
      }),
    );
    expect(await screen.findByText('Saved.')).toBeInTheDocument();
  });

  it('shows the server’s refusal instead of pretending the setting was saved', async () => {
    const client = settingsClient({
      saveTranscriberSettings: vi.fn(async () => ({ status: 'error', error: 'the transcriber URL must use http or https' })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Transcriber' }));
    await screen.findByLabelText('Transcriber server URL');
    fireEvent.click(screen.getByRole('button', { name: 'Save transcriber' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('the transcriber URL must use http or https');
    expect(screen.queryByText('Saved.')).toBeNull();
  });
});

describe('HarnessClient — transcriber plumbing', () => {
  it('loads the setting, saves it, and posts the recording body to the harness proxy', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts = {}) => {
        calls.push({ url, opts });
        if (url === '/api/transcriber-settings' && (!opts.method || opts.method === 'GET')) {
          return { ok: true, json: async () => SETTINGS };
        }
        if (url === '/api/transcriber-settings' && opts.method === 'POST') {
          return { ok: true, json: async () => ({ status: 'ok', enabled: false, url: 'http://127.0.0.1:1930' }) };
        }
        if (url === '/api/transcribe') {
          return { ok: true, json: async () => ({ status: 'ok', text: 'hello' }) };
        }
        return { ok: false, status: 404, json: async () => ({ status: 'error', error: 'no route' }) };
      },
      WebSocketImpl: noopWebSocket,
    });

    await client.loadTranscriberSettings();
    expect(client.getTranscriberSettings()).toEqual({ enabled: true, url: 'http://127.0.0.1:1929' });

    await client.saveTranscriberSettings({ enabled: false, url: 'http://127.0.0.1:1930' });
    expect(client.getTranscriberSettings()).toEqual({ enabled: false, url: 'http://127.0.0.1:1930' });

    const audio = new Blob(['audio-bytes'], { type: 'audio/webm' });
    await client.transcribeAudio(audio);
    const post = calls.find((call) => call.url === '/api/transcribe');
    expect(post.opts.method).toBe('POST');
    expect(post.opts.headers['Content-Type']).toBe('audio/webm');
    expect(post.opts.body).toBe(audio);
  });
});

// --- the hold-to-record composer control ----------------------------------

class FakeMediaRecorder {
  static instances = [];
  static isTypeSupported() {
    return true;
  }
  constructor(stream, options = {}) {
    this.stream = stream;
    this.mimeType = options.mimeType || 'audio/webm';
    this.state = 'inactive';
    this.ondataavailable = null;
    this.onstop = null;
    this.onerror = null;
    FakeMediaRecorder.instances.push(this);
  }
  start() {
    this.state = 'recording';
  }
  stop() {
    this.state = 'inactive';
    this.ondataavailable?.({ data: new Blob(['audio-bytes'], { type: this.mimeType }) });
    this.onstop?.();
  }
}

describe('Chat — hold to record', () => {
  let mediaDevices;
  let originalMediaRecorder;
  let originalDevices;
  let tracks;

  beforeEach(() => {
    FakeMediaRecorder.instances = [];
    originalMediaRecorder = globalThis.MediaRecorder;
    originalDevices = Object.getOwnPropertyDescriptor(navigator, 'mediaDevices');
    tracks = [{ stop: vi.fn() }];
    mediaDevices = { getUserMedia: vi.fn(async () => ({ getTracks: () => tracks })) };
    globalThis.MediaRecorder = FakeMediaRecorder;
    Object.defineProperty(navigator, 'mediaDevices', { configurable: true, value: mediaDevices });
  });

  afterEach(() => {
    if (originalMediaRecorder === undefined) delete globalThis.MediaRecorder;
    else globalThis.MediaRecorder = originalMediaRecorder;
    if (originalDevices) Object.defineProperty(navigator, 'mediaDevices', originalDevices);
    else delete navigator.mediaDevices;
  });

  it('starts recording while held, turns red, and fills the input when released', async () => {
    const onTranscribe = vi.fn(async () => ({ status: 'ok', text: 'transcribed words' }));
    render(
      <Chat
        items={[]}
        sending={false}
        onSubmit={() => {}}
        transcriberEnabled
        onTranscribe={onTranscribe}
      />,
    );
    const mic = screen.getByLabelText('Hold to record audio');
    expect(mic).not.toHaveClass('chat__mic--recording');

    fireEvent.pointerDown(mic);
    expect(mic).toHaveClass('chat__mic--recording');
    expect(mic).toHaveAttribute('aria-pressed', 'true');
    await waitFor(() => expect(FakeMediaRecorder.instances).toHaveLength(1));

    fireEvent.pointerUp(mic);
    expect(mic).not.toHaveClass('chat__mic--recording');
    expect(mic).toHaveAttribute('aria-pressed', 'false');

    await waitFor(() => expect(onTranscribe).toHaveBeenCalledTimes(1));
    expect(onTranscribe.mock.calls[0][0]).toBeInstanceOf(Blob);
    expect(onTranscribe.mock.calls[0][0].size).toBeGreaterThan(0);
    await waitFor(() => expect(screen.getByLabelText('Message input').value).toBe('transcribed words'));
    expect(tracks[0].stop).toHaveBeenCalled();
  });

  it('appends to a draft that was typed while the recording was under way', async () => {
    const onTranscribe = vi.fn(async () => ({ status: 'ok', text: 'hello' }));
    render(
      <Chat
        items={[]}
        sending={false}
        onSubmit={() => {}}
        transcriberEnabled
        onTranscribe={onTranscribe}
      />,
    );
    const input = screen.getByLabelText('Message input');
    fireEvent.change(input, { target: { value: 'note ' } });
    const mic = screen.getByLabelText('Hold to record audio');
    fireEvent.pointerDown(mic);
    await waitFor(() => expect(FakeMediaRecorder.instances).toHaveLength(1));
    fireEvent.pointerUp(mic);
    await waitFor(() => expect(input.value).toBe('note hello'));
  });

  it('is absent when the settings modal has disabled transcription', () => {
    render(
      <Chat
        items={[]}
        sending={false}
        onSubmit={() => {}}
        transcriberEnabled={false}
        onTranscribe={async () => ({ status: 'ok', text: 'never' })}
      />,
    );
    expect(screen.queryByLabelText('Hold to record audio')).toBeNull();
  });

  it('shows the harness’s refusal and leaves the draft alone', async () => {
    const onTranscribe = vi.fn(async () => ({ status: 'error', error: 'audio transcription is disabled' }));
    render(
      <Chat
        items={[]}
        sending={false}
        onSubmit={() => {}}
        transcriberEnabled
        onTranscribe={onTranscribe}
      />,
    );
    const mic = screen.getByLabelText('Hold to record audio');
    fireEvent.pointerDown(mic);
    await waitFor(() => expect(FakeMediaRecorder.instances).toHaveLength(1));
    fireEvent.pointerUp(mic);
    expect(await screen.findByRole('alert')).toHaveTextContent('audio transcription is disabled');
    expect(screen.getByLabelText('Message input').value).toBe('');
  });
});
