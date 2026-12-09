import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import ModelSettingsModal from '../src/ModelSettingsModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The "System prompt" settings tab and its REST surface.
 *
 * The prompt is the one thing that decides which tools a model reaches for (a prompt that
 * never mentions them is how a model ends up running `cat` and `echo` through `bash`), so
 * the tab is what makes it the operator's to change — and *Reset to default* is what puts
 * the harness's own prompt back.
 */

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

const DEFAULT_PROMPT = {
  status: 'ok',
  prompt: 'You are a helpful assistant running inside the harness.',
  default: 'You are a helpful assistant running inside the harness.',
  builtin: 'You are a helpful assistant running inside the harness.',
  custom: false,
};

describe('HarnessClient system-prompt REST methods', () => {
  it('loadSystemPrompt GETs /api/system-prompt', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => DEFAULT_PROMPT };
      },
      WebSocketImpl: noopWebSocket,
    });
    const res = await client.loadSystemPrompt();
    expect(res).toEqual(DEFAULT_PROMPT);
    expect(calls[0].url.endsWith('/api/system-prompt')).toBe(true);
    expect(calls[0].opts.method).toBeUndefined();
  });

  it('saveSystemPrompt POSTs a new prompt, or a reset', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ ...DEFAULT_PROMPT, prompt: 'custom', custom: true }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.saveSystemPrompt({ prompt: 'custom' });
    expect(calls[0].url.endsWith('/api/system-prompt')).toBe(true);
    expect(calls[0].opts.method).toBe('POST');
    expect(JSON.parse(calls[0].opts.body)).toEqual({ prompt: 'custom' });

    await client.saveSystemPrompt({ reset: true });
    expect(JSON.parse(calls[1].opts.body)).toEqual({ reset: true });
  });
});

describe('settings modal — system prompt tab', () => {
  function makeClient(overrides = {}) {
    return {
      getProviders: () => [],
      loadProviders: async () => [],
      getModelSetting: () => null,
      loadSystemPrompt: vi.fn(async () => DEFAULT_PROMPT),
      saveSystemPrompt: vi.fn(async ({ prompt, reset } = {}) => (
        reset
          ? { ...DEFAULT_PROMPT }
          : { ...DEFAULT_PROMPT, prompt, custom: prompt !== DEFAULT_PROMPT.default }
      )),
      ...overrides,
    };
  }

  afterEach(() => cleanup());

  it('starts on Models and switches to the System prompt tab, loading the prompt', async () => {
    const client = makeClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    expect(screen.queryByLabelText(/^System prompt/)).toBeNull();

    fireEvent.click(screen.getByRole('tab', { name: 'System prompt' }));
    const textarea = await screen.findByLabelText(/^System prompt/);
    await waitFor(() => expect(textarea.value).toBe(DEFAULT_PROMPT.prompt));
    expect(client.loadSystemPrompt).toHaveBeenCalledTimes(1);
    // The label says which one is in force.
    expect(textarea.labels[0].textContent).toContain('default');
  });

  it('shows a saved custom prompt as custom', async () => {
    const client = makeClient({
      loadSystemPrompt: vi.fn(async () => ({ ...DEFAULT_PROMPT, prompt: 'Be terse.', custom: true })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'System prompt' }));
    const textarea = await screen.findByLabelText(/^System prompt/);
    await waitFor(() => expect(textarea.value).toBe('Be terse.'));
    expect(textarea.labels[0].textContent).toContain('custom');
  });

  it('saves the edited prompt through the client', async () => {
    const client = makeClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'System prompt' }));
    const textarea = await screen.findByLabelText(/^System prompt/);
    await waitFor(() => expect(textarea.value).toBe(DEFAULT_PROMPT.prompt));

    fireEvent.change(textarea, { target: { value: 'Always answer in verse.' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save prompt' }));

    await waitFor(() => expect(client.saveSystemPrompt).toHaveBeenCalledWith({ prompt: 'Always answer in verse.' }));
    expect(await screen.findByText('Saved.')).toBeInTheDocument();
  });

  it('resets to the default (and puts the default back in the textarea)', async () => {
    const client = makeClient({
      loadSystemPrompt: vi.fn(async () => ({ ...DEFAULT_PROMPT, prompt: 'Mine.', custom: true })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'System prompt' }));
    const textarea = await screen.findByLabelText(/^System prompt/);
    await waitFor(() => expect(textarea.value).toBe('Mine.'));

    fireEvent.click(screen.getByRole('button', { name: 'Reset to default' }));
    await waitFor(() => expect(client.saveSystemPrompt).toHaveBeenCalledWith({ reset: true }));
    // What is in force is what is shown: the default comes back into the textarea.
    await waitFor(() => expect(textarea.value).toBe(DEFAULT_PROMPT.default));
    expect(textarea.labels[0].textContent).toContain('default');
  });

  it('surfaces a save failure', async () => {
    const client = makeClient({
      saveSystemPrompt: vi.fn(async () => ({ status: 'error', error: 'could not save system-prompt.yml: disk full' })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'System prompt' }));
    await screen.findByLabelText(/^System prompt/);
    fireEvent.click(screen.getByRole('button', { name: 'Save prompt' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('disk full');
  });
});
