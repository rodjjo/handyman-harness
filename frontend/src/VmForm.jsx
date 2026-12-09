// The manager's **create form**: a machine is defined from a recipe, and this is where the operator
// names it and overrides what the recipe carries.
//
// It is a pure view: every field's value is the `form` prop and every edit goes through `setForm`, so
// the state and the request it is submitted with stay in `VmModal.jsx`. The recipe list and the host's
// TPM answer are props too — the form reads them, it never loads them.

import { isX86Arch } from './vm.js';
import VmPortsField from './VmPortsField.jsx';

export default function VmForm({ form, setForm, recipes, status, busy, onSubmit, onOpenRecipes }) {
  /// Choosing a recipe prefills the resources it names: the form shows what the machine *will* be,
  /// and the operator may override any of it before creating.
  const chooseRecipe = (recipeId) => {
    const recipe = recipes.find((entry) => entry.id === recipeId) ?? null;
    setForm((previous) => ({
      ...previous,
      recipe: recipeId,
      diskGb: recipe?.disk_gb == null ? '' : String(recipe.disk_gb),
      memoryMb: recipe?.memory_mb == null ? '' : String(recipe.memory_mb),
      cpus: recipe?.cpus == null ? '' : String(recipe.cpus),
    }));
  };

  const chosenRecipe = recipes.find((recipe) => recipe.id === form.recipe) ?? null;

  return (
    <form className="vm__new-form" onSubmit={onSubmit} aria-label="New VM">
      <label className="vm__field vm__field--wide">
        <span>Name</span>
        <input
          aria-label="Machine name"
          value={form.name}
          onChange={(event) => setForm({ ...form, name: event.target.value })}
        />
      </label>

      {/* A machine is defined from a recipe: the recipe carries the architecture, the media
          and the resources, and the recipes dialog is where one is written. */}
      <label className="vm__field">
        <span>Recipe</span>
        <select
          aria-label="Recipe"
          title="A recipe carries the architecture, the media and the resources the machine starts with; the fields below override what it names."
          value={form.recipe}
          onChange={(event) => chooseRecipe(event.target.value)}
        >
          <option value="">Pick a recipe…</option>
          {recipes.map((recipe) => (
            <option key={recipe.id} value={recipe.id}>
              {recipe.name} ({recipe.arch}, {recipe.machine})
            </option>
          ))}
        </select>
      </label>

      {recipes.length === 0 ? (
        <p className="vm__form-note">
          No recipes in this workspace yet.{' '}
          <button
            type="button"
            className="vm__inline-link"
            title="A recipe names an architecture this host can run, its media and its resources."
            onClick={onOpenRecipes}
          >
            Write a recipe
          </button>
        </p>
      ) : chosenRecipe ? (
        /* What the chosen recipe names — state the operator reads at a glance, so it stays in
            the open rather than hiding behind the select's tooltip. */
        <p className="vm__form-note">
          {chosenRecipe.arch} · {chosenRecipe.machine || 'default machine'} · {chosenRecipe.installed_from}
          {(chosenRecipe.missing_media ?? []).length
            ? ` · ${chosenRecipe.missing_media.join(', ')} is not in the library yet`
            : ''}
        </p>
      ) : null}

      <label className="vm__field vm__field--wide">
        <span>Installation image (in the workspace)</span>
        <input
          aria-label="Installation image"
          type="text"
          placeholder="the recipe's"
          title="A file in this machine's workspace to install from instead of the medium the recipe names (isos/autoinstall.iso). It has to be there when the machine starts, not when it is created."
          value={form.installerPath}
          onChange={(event) => setForm({ ...form, installerPath: event.target.value })}
        />
      </label>

      <label className="vm__field">
        <span>Disk (GB)</span>
        <input
          aria-label="Disk size in GB"
          type="number"
          min="1"
          placeholder={chosenRecipe?.disk_gb == null ? 'the recipe’s' : String(chosenRecipe.disk_gb)}
          value={form.diskGb}
          onChange={(event) => setForm({ ...form, diskGb: event.target.value })}
        />
      </label>

      <label className="vm__field">
        <span>Memory (MB)</span>
        <input
          aria-label="Memory in MB"
          type="number"
          min="64"
          placeholder={chosenRecipe?.memory_mb == null ? 'the recipe’s' : String(chosenRecipe.memory_mb)}
          value={form.memoryMb}
          onChange={(event) => setForm({ ...form, memoryMb: event.target.value })}
        />
      </label>
      <label className="vm__field">
        <span>CPUs</span>
        <input
          aria-label="CPUs"
          type="number"
          min="1"
          placeholder={chosenRecipe?.cpus == null ? 'the recipe’s' : String(chosenRecipe.cpus)}
          value={form.cpus}
          onChange={(event) => setForm({ ...form, cpus: event.target.value })}
        />
      </label>

      <label className="vm__field vm__field--check">
        <input
          aria-label="TPM 2.0"
          type="checkbox"
          checked={form.tpm}
          // Only where it would work: the host has to have the emulator, and the guest's bus
          // has to be an x86 one. The sentence says which half is missing.
          disabled={!status?.tpm || !isX86Arch(chosenRecipe?.arch)}
          onChange={(event) => setForm({ ...form, tpm: event.target.checked })}
        />
        <span>TPM 2.0</span>
      </label>
      {!status?.tpm ? (
        <p className="vm__hint">{status?.tpm_reason || 'This host has no TPM emulator.'}</p>
      ) : null}

      <label className="vm__field">
        <span>Keyboard layout</span>
        <input
          aria-label="Keyboard layout"
          type="text"
          placeholder="en-us"
          title="The layout the guest runs, as QEMU names it (en-us, pt-br, …). Your own keyboard may be on a different one: what is sent is the character you typed, placed where the guest keeps it."
          value={form.keyboard}
          onChange={(event) => setForm({ ...form, keyboard: event.target.value })}
        />
      </label>

      <label className="vm__field vm__field--wide">
        <span>Shared folder</span>
        <input
          aria-label="Shared folder"
          type="text"
          placeholder="none"
          title="A folder in this machine's workspace, created when it starts and mounted read-write in the guest over 9p (empty means the guest sees no host files)."
          value={form.share}
          onChange={(event) => setForm({ ...form, share: event.target.value })}
        />
      </label>

      {/* The same **table and small mapping modal** the settings dialog edits with: the spec's
          port configuration is that table, not a text field, and one component serving both is
          also what keeps the two spellings from drifting. */}
      <div className="vm__field--wide">
        <VmPortsField ports={form.ports} onChange={(ports) => setForm({ ...form, ports })} />
      </div>

      <button type="submit" className="vm__create" disabled={busy || !form.recipe}>
        {busy ? 'Creating…' : 'Create machine'}
      </button>
      {/* A base image's disk is made by the server, and the first machine to use a large image
          reads it once: the work is not instant, so the form says what is happening rather than
          looking hung (the operator's *"we have no feedback"*). */}
      {busy ? (
        <p className="vm__form-note" role="status">
          Creating {form.name.trim() || 'the machine'}: its disk is being made in the workspace. A
          base image is overlaid, never copied — the first machine to use a large one reads it
          once, which can take a while.
        </p>
      ) : null}
    </form>
  );
}
