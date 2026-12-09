import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';
import VmRecipesModal, { recipeResources, recipeToForm, formToRecipe } from '../src/VmRecipesModal.jsx';

/**
 * The recipe **form** (`specs/virtual-machine-front-end.md`): the editor for one recipe, or a blank
 * one for a new recipe. The list and its add/edit/remove toolbar are the Virtual machines tab's, so
 * every case here goes through the props — `editRecipeId` says what to edit, and its absence means a
 * blank form — and nothing in the dialog lists, selects or deletes a recipe.
 *
 * The architecture picker is the point worth pinning: it offers what this host's QEMU can run
 * (`GET /api/vm-architectures` derives it from the `qemu-system-*` binaries), it *shows* the ones
 * that are missing with the binary's name, and it keeps a recipe's own choice when that choice is
 * one of the missing ones — an edit must not silently rewrite a recipe to a platform this host
 * happens to have.
 */

const SESSION = 'sess-1';

const ARCHITECTURES = {
  status: 'ok',
  architectures: [
    { arch: 'x86_64', binary: 'qemu-system-x86_64', machine: 'q35', present: true },
    { arch: 'aarch64', binary: 'qemu-system-aarch64', machine: 'virt', present: false },
    { arch: 'riscv64', binary: 'qemu-system-riscv64', machine: 'virt', present: false },
  ],
};

/// The book the form is opened from, and the fallback when the detail route cannot answer.
const RECIPES = {
  status: 'ok',
  recipes: [
    {
      id: 'debian-13-amd64-netinst',
      name: 'Debian 13 netinst',
      arch: 'x86_64',
      machine: 'q35',
      summary: 'a serial netinst',
      installed_from: 'installer: debian-13-amd64-netinst',
      media: { installer: 'debian-13-amd64-netinst' },
      memory_mb: 2048,
      cpus: 2,
      disk_gb: 20,
      display: 'serial',
      missing_media: ['debian-13-amd64-netinst'],
    },
    {
      id: 'riscv64-virt',
      name: 'RISC-V 64 (virt)',
      arch: 'riscv64',
      machine: 'virt',
      summary: null,
      installed_from: 'installer: riscv64-virt-iso',
      media: { installer: 'riscv64-virt-iso' },
      memory_mb: 2048,
      cpus: 2,
      disk_gb: 8,
      display: null,
      missing_media: ['riscv64-virt-iso'],
    },
  ],
};

const IMAGES = {
  status: 'ok',
  images: [
    { id: 'alpine-virt', name: 'alpine-virt.iso', kind: 'installer', arch: 'x86_64' },
    { id: 'debian-13-base', name: 'debian-13-base', kind: 'base', arch: 'x86_64' },
  ],
};

/// The whole recipe the edit form loads: it carries fields the form does not show (install steps,
/// cpu), which an edit has to preserve.
const WHOLE = {
  id: 'debian-13-amd64-netinst',
  name: 'Debian 13 netinst',
  arch: 'x86_64',
  machine: 'q35',
  cpu: 'cortex-a72',
  media: { installer: 'debian-13-amd64-netinst' },
  memory_mb: 2048,
  cpus: 2,
  disk_gb: 20,
  display: 'serial',
  install: { expect: 'Boot menu', send: ['install console=ttyS0'], done_when: { console_matches: 'login:' } },
  summary: 'a serial netinst',
};

function fakeClient(overrides = {}) {
  return {
    getVmImages: () => IMAGES,
    loadVmImages: vi.fn(async () => IMAGES),
    loadVmRecipes: vi.fn(async () => RECIPES),
    loadVmArchitectures: vi.fn(async () => ARCHITECTURES),
    getVmRecipe: vi.fn(async () => ({ status: 'ok', recipe: WHOLE, missing_media: [] })),
    createVmRecipe: vi.fn(async () => ({ status: 'ok', recipe: { ...RECIPES.recipes[0], id: 'my-recipe' } })),
    updateVmRecipe: vi.fn(async () => ({ status: 'ok', recipe: RECIPES.recipes[0] })),
    ...overrides,
  };
}

afterEach(cleanup);

describe('VmRecipesModal helpers', () => {
  it('reads a recipe out of the form and back into it', () => {
    const form = recipeToForm(WHOLE);
    expect(form).toMatchObject({ name: 'Debian 13 netinst', arch: 'x86_64', mediaKind: 'installer', mediaId: 'debian-13-amd64-netinst' });
    expect(formToRecipe(form)).toEqual({
      name: 'Debian 13 netinst',
      arch: 'x86_64',
      machine: 'q35',
      media: { installer: 'debian-13-amd64-netinst' },
      memory_mb: 2048,
      cpus: 2,
      disk_gb: 20,
      summary: 'a serial netinst',
    });
    // A blank form is a blank-disk recipe with no media key carried over.
    expect(formToRecipe(recipeToForm({ name: 'x', arch: 'x86_64', media: {} })).media).toEqual({});
    expect(recipeResources({ memory_mb: 512, cpus: 1, disk_gb: 4 })).toBe('512 MB · 1 CPU · 4 GB disk');
    expect(recipeResources({})).toBe('the harness defaults');
  });
});

describe('VmRecipesModal', () => {
  it('is a blank recipe form when the panel asked for no recipe', async () => {
    // No `editRecipeId` is the panel's *New recipe* (and the machine dialog's *New recipe…*): a blank
    // form on a platform this host can run — and no list, no toolbar and nothing to delete in it.
    const client = fakeClient();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    await waitFor(() => expect(screen.getByLabelText('Architecture').value).toBe('x86_64'));
    expect(screen.getByLabelText('Recipe name').value).toBe('');
    expect(screen.getByRole('button', { name: 'Create recipe' })).toBeTruthy();
    expect(screen.queryByRole('toolbar')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Remove' })).toBeNull();
    // The pickers come from the client: the architectures, the library's media and the book.
    expect(client.loadVmArchitectures).toHaveBeenCalledWith(SESSION);
    expect(client.loadVmImages).toHaveBeenCalledWith(SESSION);
    expect(client.loadVmRecipes).toHaveBeenCalledWith(SESSION);
    // …and nothing is *fetched*: there is no recipe to edit.
    expect(client.getVmRecipe).not.toHaveBeenCalled();
  });

  it('opens the recipe the panel asked for, loaded whole', async () => {
    const client = fakeClient();
    render(
      <VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="debian-13-amd64-netinst" />,
    );

    await waitFor(() => expect(client.getVmRecipe).toHaveBeenCalledWith(SESSION, 'debian-13-amd64-netinst'));
    await waitFor(() => expect(screen.getByLabelText('Recipe name').value).toBe('Debian 13 netinst'));
    expect(screen.getByRole('button', { name: 'Save recipe' })).toBeTruthy();
  });

  it('falls back on the book when the detail route cannot answer', async () => {
    // The panel's row is a summary of the same recipe: a failed second request must not leave the
    // operator with an empty form for a recipe that is right there in the book.
    const client = fakeClient({ getVmRecipe: vi.fn(async () => null) });
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="riscv64-virt" />);

    await waitFor(() => expect(screen.getByLabelText('Recipe name').value).toBe('RISC-V 64 (virt)'));
    expect(screen.getByLabelText('Architecture').value).toBe('riscv64');
  });

  it('says so when the recipe is not in this harness at all', async () => {
    const client = fakeClient({
      getVmRecipe: vi.fn(async () => null),
      loadVmRecipes: vi.fn(async () => ({ status: 'ok', recipes: [] })),
    });
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="gone" />);

    expect(await screen.findByRole('alert')).toHaveTextContent("the recipe 'gone' is not in this harness");
  });

  it('picks the architecture from what this host can run, and shows what it cannot', async () => {
    const client = fakeClient();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await waitFor(() => expect(screen.getByLabelText('Architecture').value).toBe('x86_64'));
    expect(client.loadVmArchitectures).toHaveBeenCalledWith(SESSION);

    const arch = screen.getByLabelText('Architecture');
    const options = Array.from(arch.options).map((option) => option.value);
    expect(options).toEqual(['', 'x86_64', 'aarch64', 'riscv64']);
    // The one binary this host has is offered; the ones it does not are disabled *and* say why.
    expect(arch.options[1].disabled).toBe(false);
    expect(arch.options[2].disabled).toBe(true);
    expect(arch.options[2].textContent).toContain('not installed (qemu-system-aarch64)');
    // The line that used to stand under the picker is its tooltip now: the form's space is for fields.
    expect(arch.getAttribute('title')).toMatch(/Runnable here: x86_64/);
    // A new recipe starts on a platform that can actually run.
    expect(arch.value).toBe('x86_64');
  });

  it('writes a recipe: name, architecture, media and the resources', async () => {
    const client = fakeClient();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await waitFor(() => expect(screen.getByLabelText('Architecture').value).toBe('x86_64'));

    fireEvent.change(screen.getByLabelText('Recipe name'), { target: { value: 'My Alpine' } });
    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '1024' } });
    fireEvent.change(screen.getByLabelText('CPUs'), { target: { value: '1' } });
    fireEvent.change(screen.getByLabelText('Disk size in GB'), { target: { value: '6' } });
    fireEvent.change(screen.getByLabelText('Media kind'), { target: { value: 'installer' } });
    fireEvent.change(screen.getByLabelText('Installer'), { target: { value: 'alpine-virt' } });
    fireEvent.change(screen.getByLabelText('Recipe summary'), { target: { value: 'mine' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create recipe' }));

    await waitFor(() =>
      expect(client.createVmRecipe).toHaveBeenCalledWith(SESSION, {
        name: 'My Alpine',
        arch: 'x86_64',
        machine: undefined,
        media: { installer: 'alpine-virt' },
        memory_mb: 1024,
        cpus: 1,
        disk_gb: 6,
        summary: 'mine',
      }),
    );
    // The form stays open and says what happened: the panel's list is what changes, through `onChanged`.
    expect(await screen.findByRole('status')).toHaveTextContent('Saved');
  });

  it('edits a recipe without losing the fields the form does not show', async () => {
    const client = fakeClient();
    render(
      <VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="debian-13-amd64-netinst" />,
    );
    await waitFor(() => expect(client.getVmRecipe).toHaveBeenCalledWith(SESSION, 'debian-13-amd64-netinst'));
    // The whole recipe is what the form was filled from, so the install steps are known…
    fireEvent.change(screen.getByLabelText('Memory in MB'), { target: { value: '3072' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save recipe' }));

    // …and the save carries them (with `cpu`) even though the form has no field for either.
    await waitFor(() =>
      expect(client.updateVmRecipe).toHaveBeenCalledWith(
        SESSION,
        'debian-13-amd64-netinst',
        expect.objectContaining({
          name: 'Debian 13 netinst',
          arch: 'x86_64',
          memory_mb: 3072,
          cpu: 'cortex-a72',
          install: expect.objectContaining({ expect: 'Boot menu' }),
        }),
      ),
    );
  });

  it('keeps media the library does not have yet, and drops the install steps with the media', async () => {
    const client = fakeClient();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="riscv64-virt" />);
    await waitFor(() => expect(screen.getByLabelText('Recipe name').value).toBe('Debian 13 netinst'));
    // The form was filled from the *loaded* recipe (Debian, whose installer is also not in the
    // library): the option is there so an edit cannot silently drop it.
    expect(Array.from(screen.getByLabelText('Installer').options).some((option) => option.value === 'debian-13-amd64-netinst')).toBe(true);

    // Choosing "a blank disk" clears the media and, with it, the install steps that only made
    // sense with one — the store would refuse the contradiction otherwise.
    fireEvent.change(screen.getByLabelText('Media kind'), { target: { value: 'none' } });
    expect(screen.queryByLabelText('Installer')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Save recipe' }));

    await waitFor(() => {
      const sent = client.updateVmRecipe.mock.calls[0][2];
      expect(sent.media).toEqual({});
      expect(sent.install).toBeUndefined();
      expect(sent.cpu).toBe('cortex-a72');
    });
  });

  it('shows the backend’s sentence when it refuses, and keeps the form', async () => {
    const client = fakeClient({
      createVmRecipe: vi.fn(async () => ({ status: 'error', error: "a recipe 'my-alpine' is already here: edit it instead" })),
    });
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);

    fireEvent.change(await screen.findByLabelText('Recipe name'), { target: { value: 'My Alpine' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create recipe' }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('already here');
    expect(screen.getByLabelText('Recipe name').value).toBe('My Alpine');
    expect(screen.getByRole('button', { name: 'Create recipe' })).toBeTruthy();
  });

  it('refuses a form with no name before asking the backend', async () => {
    const client = fakeClient();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} />);
    await waitFor(() => expect(screen.getByLabelText('Architecture').value).toBe('x86_64'));

    fireEvent.click(screen.getByRole('button', { name: 'Create recipe' }));
    expect(client.createVmRecipe).not.toHaveBeenCalled();
    expect((await screen.findByRole('alert')).textContent).toContain('needs a name');
  });

  it('goes on editing what it just created, and tells the panel', async () => {
    // A recipe that has just been created has an id: the next *Save* updates it instead of asking the
    // backend to create the same name twice.
    const client = fakeClient();
    const onChanged = vi.fn();
    render(<VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} onChanged={onChanged} />);

    fireEvent.change(await screen.findByLabelText('Recipe name'), { target: { value: 'My Alpine' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create recipe' }));
    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Save recipe' })).toBeTruthy());

    fireEvent.click(screen.getByRole('button', { name: 'Save recipe' }));
    await waitFor(() =>
      expect(client.updateVmRecipe).toHaveBeenCalledWith(
        SESSION,
        'my-recipe',
        // …keeping what the operator typed (the fake's saved recipe carries the fixture's name, but
        // the form sends its own values).
        expect.objectContaining({ name: 'My Alpine' }),
      ),
    );
    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(2));
  });

  it('discards what was typed with Cancel, and closes on Escape', async () => {
    const client = fakeClient();
    const onClose = vi.fn();
    render(
      <VmRecipesModal client={client} sessionId={SESSION} onClose={onClose} editRecipeId="debian-13-amd64-netinst" />,
    );
    await waitFor(() => expect(screen.getByLabelText('Recipe name').value).toBe('Debian 13 netinst'));

    // *Cancel* is a discard, not a close: the form goes back to what it opened with, and the dialog
    // stays where it is.
    fireEvent.change(screen.getByLabelText('Recipe name'), { target: { value: 'Typed over it' } });
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.getByLabelText('Recipe name').value).toBe('Debian 13 netinst');
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });

  it("offers the machine types of the chosen architecture's QEMU, as a select", async () => {
    // The operator's two asks together: *"Machine type can be a combobox instead of a free input …
    // `qemu-system-<arch> -machine help`"* and then *"the field machine is supposed to be a combobox where
    // the user can select … the user should not type, should select"*. So it is a **select**, built from
    // the boards this host's QEMU listed for the architecture the form is on — with the platform's own
    // default as the empty first option, because naming no board at all is a real choice. (The caching is
    // the client's — it owns the host's QEMU answer — and `App.test.jsx` pins that one fetch serves
    // every ask.)
    const client = fakeClient({
      loadVmMachineTypes: vi.fn(async (sessionId, arch) => ({
        status: 'ok',
        arch,
        machines: arch === 'aarch64' ? ['raspi3b', 'virt'] : ['microvm', 'pc', 'q35'],
        error: null,
      })),
    });
    const { container } = render(
      <VmRecipesModal client={client} sessionId={SESSION} onClose={vi.fn()} editRecipeId="debian-13-amd64-netinst" />,
    );
    await waitFor(() => expect(screen.getByLabelText('Machine type').value).toBe('q35'));

    const field = screen.getByLabelText('Machine type');
    expect(field.tagName).toBe('SELECT', 'a board is chosen, never typed');
    await waitFor(() =>
      expect([...field.options].map((option) => option.value)).toEqual(['', 'microvm', 'pc', 'q35']),
    );
    // The empty option is the platform's default, and it says which board that is.
    expect(field.options[0].textContent).toBe('the platform’s default (q35)');
    expect(client.loadVmMachineTypes).toHaveBeenCalledWith(SESSION, 'x86_64');
    expect(field.getAttribute('title')).toMatch(/-machine help/);

    // Changing the architecture asks for that architecture's boards — the Pi's `raspi3b` among them,
    // which is what makes a Pi recipe writable from the form — and the board goes back to the new
    // platform's default, because the list under it has changed.
    fireEvent.change(screen.getByLabelText('Architecture'), { target: { value: 'aarch64' } });
    await waitFor(() =>
      expect([...field.options].map((option) => option.value)).toEqual(['', 'raspi3b', 'virt']),
    );
    expect(field.value).toBe('');
    expect(client.loadVmMachineTypes).toHaveBeenCalledWith(SESSION, 'aarch64');

    // Picking one is a choice from the list, and it is what the form saves.
    fireEvent.change(field, { target: { value: 'raspi3b' } });
    expect(field.value).toBe('raspi3b');
    expect(container.querySelectorAll('#vm-recipe-machine-types')).toHaveLength(0, 'no free-text widget is left');
  });

  it('keeps a board this host does not list, and says why the list is empty', async () => {
    // Two cases the select has to survive without becoming a text box again: a definition naming a board
    // this host's QEMU does not offer (an edit must not silently rewrite it), and a host with no QEMU for
    // that architecture at all (the field still offers the default, and its tooltip is the sentence).
    const piRecipe = { ...RECIPES.recipes[0], id: 'pi-on-a-newer-qemu', machine: 'raspi3b', arch: 'aarch64' };
    const withList = fakeClient({
      getVmRecipe: vi.fn(async () => ({ status: 'ok', recipe: piRecipe, missing_media: [] })),
      // This host's QEMU lists only `virt` for aarch64 — the recipe names a board it does not have.
      loadVmMachineTypes: vi.fn(async (_sessionId, arch) => ({ status: 'ok', arch, machines: ['virt'], error: null })),
    });
    const { unmount } = render(
      <VmRecipesModal client={withList} sessionId={SESSION} onClose={vi.fn()} editRecipeId="pi-on-a-newer-qemu" />,
    );
    // Wait for the **list**, not only for the definition's own board: the saved recipe and the host's
    // machine types arrive from two separate promises, so asserting the options as soon as the select
    // holds `raspi3b` raced the second one — which failed under the full suite's load while passing in
    // isolation.
    await waitFor(() => expect(
      [...screen.getByLabelText('Machine type').options].map((option) => option.value),
    ).toEqual(['', 'raspi3b', 'virt']));
    const kept = screen.getByLabelText('Machine type');
    expect(kept.tagName).toBe('SELECT');
    expect(kept.options[1].textContent).toMatch(/not offered by this host/);
    unmount();

    const noList = fakeClient({
      loadVmMachineTypes: vi.fn(async (_sessionId, arch) => ({ status: 'ok', arch, machines: [], error: 'no qemu' })),
    });
    render(<VmRecipesModal client={noList} sessionId={SESSION} onClose={vi.fn()} editRecipeId="debian-13-amd64-netinst" />);
    await waitFor(() => expect(screen.getByLabelText('Machine type').value).toBe('q35'));
    const empty = screen.getByLabelText('Machine type');
    expect(empty.tagName).toBe('SELECT');
    expect([...empty.options].map((option) => option.value)).toEqual(['', 'q35']);
    expect(empty.getAttribute('title')).toMatch(/no list of boards for x86_64/);
  });
});
