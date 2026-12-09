import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import ModelSettingsModal from '../src/ModelSettingsModal.jsx';
import { HarnessClient } from '../src/client.js';

/**
 * The "Path restrictions" settings tab and its REST surface.
 *
 * - `loadPathRestrictions` / `savePathRestrictions` are asserted against a real
 *   `HarnessClient` with a `fetchImpl` mock (URL, method, body).
 * - The tab is rendered through the real `ModelSettingsModal` and driven with a fake
 *   client, so the tab switch, the loaded lists and the validation error are covered.
 */

// The real stylesheet, as text (the pattern `Themes.test.js` uses): the point is the file the app
// ships. Vitest answers an empty module for a stylesheet import, whatever the query.
function sessionsStylesheet() {
  for (const candidate of ['src/sessions.css', resolve('frontend', 'src', 'sessions.css')]) {
    const path = resolve(process.cwd(), candidate);
    if (existsSync(path)) return readFileSync(path, 'utf8');
  }
  throw new Error(`sessions.css was not found from ${process.cwd()}`);
}

const noopWebSocket = () => ({
  onopen: null, onclose: null, onerror: null, onmessage: null,
  send() {}, close() {}, addEventListener() {}, removeEventListener() {},
});

const DEFAULT_POLICY = {
  status: 'ok',
  blocked: [],
  allow_read: [],
  allow_list_only: false,
  read_restricted: false,
  system_read_roots: ['/usr', '/bin'],
  effective_read_roots: ['/', '/usr', '/bin'],
  effective_list_roots: [],
};

describe('HarnessClient path-restriction REST methods', () => {
  it('loadPathRestrictions GETs /api/path-restrictions', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => DEFAULT_POLICY };
      },
      WebSocketImpl: noopWebSocket,
    });
    const res = await client.loadPathRestrictions();
    expect(res).toEqual(DEFAULT_POLICY);
    expect(calls[0].url.endsWith('/api/path-restrictions')).toBe(true);
    expect(calls[0].opts.method).toBeUndefined();
  });

  it('savePathRestrictions POSTs the three fields', async () => {
    const calls = [];
    const client = new HarnessClient({
      fetchImpl: async (url, opts) => {
        calls.push({ url, opts });
        return { ok: true, json: async () => ({ ...DEFAULT_POLICY, blocked: ['/'] }) };
      },
      WebSocketImpl: noopWebSocket,
    });
    await client.savePathRestrictions({ blocked: ['/'], allow_read: ['/home/me/docs'], allow_list_only: true });
    const call = calls[0];
    expect(call.url.endsWith('/api/path-restrictions')).toBe(true);
    expect(call.opts.method).toBe('POST');
    expect(JSON.parse(call.opts.body)).toEqual({
      blocked: ['/'],
      allow_read: ['/home/me/docs'],
      allow_list_only: true,
    });
  });

  it('keeps the server\'s refusal when a save is rejected', async () => {
    // The refusal **is** the API's answer: a policy that cannot be enforced (a blocked path inside an
    // allowed one, or an allowed path that would open a whole home) comes back as a `400` carrying the
    // sentence to show. Dropping it into a `null` left the tab with a generic failure and a list the
    // operator could not fix.
    const refusal = {
      status: 'error',
      error: "cannot allow '/home/me': it would open the whole home '/home/me' — allow a path *inside* it instead",
    };
    const client = new HarnessClient({
      fetchImpl: async () => ({ ok: false, status: 400, json: async () => refusal }),
      WebSocketImpl: noopWebSocket,
    });
    const res = await client.savePathRestrictions({ blocked: [], allow_read: ['/home/me'], allow_list_only: false });
    expect(res).toEqual(refusal);
  });
});

describe('settings modal — path restrictions tab', () => {
  function makeClient(overrides = {}) {
    return {
      getProviders: () => [],
      loadProviders: async () => [],
      getModelSetting: () => null,
      loadPathRestrictions: vi.fn(async () => DEFAULT_POLICY),
      savePathRestrictions: vi.fn(async (body) => ({
        ...DEFAULT_POLICY,
        ...body,
        // Mirrors the server: only a block of `/` (or the explicit flag) is allow-list mode; a
        // block of some other path merely subtracts it and adds the listing tier.
        read_restricted: body.blocked.includes('/') || body.allow_list_only,
        effective_read_roots: ['/usr', '/bin', ...body.allow_read],
        effective_list_roots: body.blocked.length > 0 && !body.blocked.includes('/') ? ['/'] : [],
      })),
      ...overrides,
    };
  }

  afterEach(() => cleanup());

  it('uses the fixed-size settings modal so switching tabs does not resize it', () => {
    const client = makeClient();
    const { container } = render(<ModelSettingsModal client={client} onClose={() => {}} />);
    // CSS gives `.modal--settings` one stable height (sized for the taller tab) with a
    // filling, scrolling body; the class is the hook that keeps the two tabs congruent.
    expect(container.querySelector('.modal--settings')).toBeTruthy();
  });

  it('lays a tab out as a grid of fields, wide enough to use three columns', () => {
    // The operator's report: *"That dialog is small we need to make it wider with components aligned
    // in 3 columns so we can have better space inside each tab."* The width itself is CSS (and a live
    // browser probe measures it); what this pins is the shape that makes the columns possible: a tab's
    // body is `settings__grid`, each field is one `.settings__field` cell, and everything else — the
    // intro prose, the lists, an error — is not a cell, so the stylesheet gives it the whole row.
    const client = makeClient();
    const { container } = render(<ModelSettingsModal client={client} onClose={() => {}} />);
    const dialog = container.querySelector('.modal--settings');
    expect(dialog).toBeTruthy();
    const body = dialog.querySelector('.modal__body');
    expect(body.classList.contains('settings__grid')).toBe(true);
    const cells = (node) => [...node.children].filter((child) => child.classList.contains('settings__field'));
    expect(cells(body).length).toBe(4, 'Providers: id, name, key reference, base URL');
    for (const cell of cells(body)) {
      expect(cell.querySelector('.modal__label')).toBeTruthy();
      expect(cell.querySelector('input')).toBeTruthy();
    }
    // The prose is a sibling of the cells, not one of them: it takes the row's whole width.
    expect([...body.children].some((child) => child.classList.contains('provider-settings__intro'))).toBe(true);
    // …and the footer is outside the region that scrolls.
    expect(dialog.querySelector('.modal__footer').closest('.modal__body')).toBeNull();

    // The Path restrictions tab is the **pair** variant: two editors side by side rather than a third
    // of the width each.
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    const paths = dialog.querySelector('.modal__body');
    expect(paths.classList.contains('settings__grid--pair')).toBe(true);
    expect(cells(paths).length).toBe(2, 'blocked paths and allowed paths');
    for (const cell of cells(paths)) {
      expect(cell.querySelector('textarea')).toBeTruthy();
    }
  });

  it('scopes the grid to the dialog, so it beats the base modal body', () => {
    // The DOM shape above is not enough: the columns are `sessions.css`, and that file already carried
    // a base `.modal__body { display: flex; flex-direction: column }`. A bare `.settings__grid
    // { display: grid }` sits **earlier** in the file, so at equal specificity the later flex rule won
    // and every field stacked in one narrow column — the grid rule was in the served bundle and
    // visibly doing nothing (found by measuring the real dialog, not by reading the CSS). Scoping the
    // rules to `.modal--settings` is the fix, and this reads the shipped stylesheet to keep it.
    // Comments come out first: the file explains itself in prose, and a comment sitting before a
    // selector would otherwise be captured as part of it.
    const css = sessionsStylesheet().replace(/\/\*[\s\S]*?\*\//g, '');
    const rules = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((match) => ({
      selector: match[1].trim().replace(/\s+/g, ' '),
      body: match[2].replace(/\s+/g, ' '),
    }));
    const find = (selector) => rules.find((rule) => rule.selector === selector);

    // The hazard itself, so the reason for the scoping is checkable rather than remembered.
    const base = find('.modal__body');
    expect(base, 'the base .modal__body rule is what the grid has to outrank').toBeTruthy();
    expect(base.body).toContain('display: flex');
    expect(base.body).toContain('flex-direction: column');

    // The fix: a dialog-scoped selector (0,3,0 against the base rule's 0,1,0) asks for the grid.
    const grid = find('.modal--settings .modal__body.settings__grid');
    expect(grid, 'the grid body is scoped to the dialog').toBeTruthy();
    expect(grid.body).toContain('display: grid');
    expect(grid.body).toContain('repeat(3, minmax(0, 1fr))');

    // And no grid rule is left unscoped, which is the trap this test exists for.
    // `.workspace-settings__grid` is a different, inner element of the other dialog — the exact class
    // token is what is meant here.
    for (const rule of rules.filter((r) => /\.settings__grid/.test(r.selector))) {
      expect(rule.selector, `${rule.selector} must be scoped to the dialog`).toContain('.modal--settings');
    }

    // The system prompt is the whole point of its tab: it spans every column instead of a third.
    expect(find('.modal--settings .settings__grid > .settings__field--full').body).toContain('grid-column: 1 / -1');
    // The dialog is the wider one the operator asked for.
    expect(find('.modal--settings').body).toMatch(/width:\s*min\(56rem/);
  });

  it('starts on the Providers tab and switches to Path restrictions', async () => {
    const client = makeClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    // Providers is the default tab: the first thing a deployment needs is somewhere to send.
    expect(screen.getByLabelText('Provider id')).toBeTruthy();
    expect(screen.queryByLabelText('Blocked paths (no access at all)')).toBeNull();

    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    await screen.findByLabelText('Blocked paths (no access at all)');
    expect(client.loadPathRestrictions).toHaveBeenCalledTimes(1);
  });

  it('loads the saved policy into the lists and shows what it means', async () => {
    const client = makeClient({
      loadPathRestrictions: vi.fn(async () => ({
        ...DEFAULT_POLICY,
        blocked: ['/'],
        allow_read: ['/home/me/docs'],
        read_restricted: true,
        effective_read_roots: ['/usr', '/bin', '/home/me/docs'],
      })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));

    const blocked = await screen.findByLabelText('Blocked paths (no access at all)');
    await waitFor(() => expect(blocked.value).toBe('/'));
    expect(screen.getByLabelText('Allowed paths (read outside the workspace)').value).toBe('/home/me/docs');
    // The consequence of a block is spelled out, with the roots the sandbox will grant.
    expect(screen.getByText(/allow-list mode/)).toBeInTheDocument();
    expect(document.querySelector('.path-restrictions__effective')).toHaveTextContent('/home/me/docs');
    expect(document.querySelector('.path-restrictions__system')).toHaveTextContent('/usr');
  });

  it('shows that an ordinary block subtracts, and what it cannot hide', async () => {
    // The common case: one blocked path that is not `/`. Outside reads are *not* in allow-list
    // mode, and the listing tier is what keeps the directories around the block navigable — so
    // the tab says so, including the bound (a blocked entry's name stays visible).
    const client = makeClient({
      loadPathRestrictions: vi.fn(async () => ({
        ...DEFAULT_POLICY,
        blocked: ['/media/backup'],
        effective_read_roots: ['/home', '/usr'],
        effective_list_roots: ['/'],
      })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    await screen.findByLabelText('Blocked paths (no access at all)');

    expect(screen.getByText(/everything else outside the workspace stays readable/)).toBeInTheDocument();
    expect(screen.queryByText(/allow-list mode/)).toBeNull();
    expect(document.querySelector('.path-restrictions__listing')).toHaveTextContent('Listing-only roots');
    expect(document.querySelector('.path-restrictions__listing')).toHaveTextContent('/');
  });

  it('saves the edited lists (one path per line) through the client', async () => {
    const client = makeClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    const blocked = await screen.findByLabelText('Blocked paths (no access at all)');
    await waitFor(() => expect(blocked.value).toBe(''));

    fireEvent.change(blocked, { target: { value: '  /var  \n\n/home/me/private\n' } });
    fireEvent.change(screen.getByLabelText('Allowed paths (read outside the workspace)'), { target: { value: '/home/me/docs' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save restrictions' }));

    await waitFor(() =>
      expect(client.savePathRestrictions).toHaveBeenCalledWith({
        // Blank lines and surrounding whitespace are trimmed away.
        blocked: ['/var', '/home/me/private'],
        allow_read: ['/home/me/docs'],
        allow_list_only: false,
      }),
    );
  });

  it('surfaces the validation error for an unenforceable policy', async () => {
    const client = makeClient({
      savePathRestrictions: vi.fn(async () => ({ status: 'error', error: "cannot block '/home/me/docs/.ssh': it is inside the allowed path '/home/me/docs'" })),
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    await screen.findByLabelText('Blocked paths (no access at all)');
    fireEvent.click(screen.getByRole('button', { name: 'Save restrictions' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('inside the allowed path');
  });

  it('shows the server\'s reason when the policy cannot be saved (a real client, a 400 body)', async () => {
    // The whole way through: the tab with the **real** client, a mocked fetch that answers the save the
    // way the server does for a whole-home grant. Before `savePathRestrictions` kept the body, the
    // operator saw "Could not load the path restrictions." and no way to know what to change.
    const refusal = {
      status: 'error',
      error: "cannot allow '/home/me': it would open the whole home '/home/me' (a home's documents, keys and credentials are closed by the sandbox's own rule) — allow a path *inside* it instead",
    };
    const client = new HarnessClient({
      fetchImpl: async (url, opts) =>
        opts && opts.method === 'POST'
          ? { ok: false, status: 400, json: async () => refusal }
          : { ok: true, json: async () => DEFAULT_POLICY },
      WebSocketImpl: noopWebSocket,
    });
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    await screen.findByLabelText('Blocked paths (no access at all)');
    fireEvent.click(screen.getByRole('button', { name: 'Save restrictions' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('open the whole home');
  });

  it('tells the operator how a path inside a home works', async () => {
    const client = makeClient();
    render(<ModelSettingsModal client={client} onClose={() => {}} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Path restrictions' }));
    await screen.findByLabelText('Allowed paths (read outside the workspace)');
    // The tab's own words, next to the list they are about.
    expect(screen.getByText(/A path inside a home/)).toHaveTextContent('re-opens exactly that subtree');
    expect(screen.getByText(/A path inside a home/)).toHaveTextContent('the rest of the home stays closed');
  });
});
