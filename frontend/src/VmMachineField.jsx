// The **Machine type** field, shared by the two dialogs that define one: the recipe editor and the
// image editor.
//
// It is a **select**, like the architecture picker beside it, and never a text box: the boards are the
// ones this host's QEMU actually offers (`qemu-system-<arch> -machine help`, read once per architecture
// by the manager and cached by the client), so an operator chooses from the list instead of typing a
// name — which is how a typo used to become a machine that failed at its first start, deep inside QEMU,
// where a typo and a real board read exactly the same (`specs/qemu-vms-specs.md` §1.1).
//
// Two values the list may not carry are still selectable, because both are real:
//
// * **the platform's default** is the empty value — it is what a definition means when it names no
//   board at all, and it is the first option, saying which board that is (`virt`, `q35`, …);
// * **the value the definition already has**, when this host's QEMU does not list it (an older recipe
//   naming `raspi4b` on a QEMU 6.2 host). It is shown as its own option and marked: an edit must not
//   silently rewrite a definition to a board this host happens to have, which is the rule the
//   architecture picker beside it already follows.
//
// With no list at all — a host with no QEMU for that architecture — the field still offers the default
// and whatever the definition named, and its tooltip is the sentence explaining why the list is empty.
// Nothing is written under the field: the operator's rule is that an explanation is a tooltip.

import { useEffect, useState } from 'react';

export default function VmMachineField({
  client,
  sessionId = '',
  arch = '',
  value = '',
  onChange,
  label = 'Machine type',
  /// The dialog's own field class (`vm-recipes__field`, `vm-images__field`): each form styles its
  /// fields, and this component does not know which dialog it is in.
  fieldClass = 'vm__field',
  /// The board the **platform** takes when nothing names one (`virt` for aarch64, `q35` for x86_64):
  /// the empty option says it, so "no board named" is a choice with a visible meaning.
  defaultMachine = '',
  disabled = false,
}) {
  const [machines, setMachines] = useState([]);

  // The boards of the architecture the form is on. The **client** caches the answer per architecture
  // (it is a property of the host's QEMU binary), so a dialog opening twice, or an architecture picker
  // moving back and forth, is not a request each time; a request that fails leaves the list empty and
  // the tooltip says so.
  useEffect(() => {
    const wanted = arch;
    if (!wanted) {
      setMachines([]);
      return undefined;
    }
    let live = true;
    (async () => {
      const body = await (client?.loadVmMachineTypes?.(sessionId, wanted)?.catch?.(() => null) ?? Promise.resolve(null));
      if (!live) return;
      setMachines(Array.isArray(body?.machines) ? body.machines : []);
    })();
    return () => {
      live = false;
    };
  }, [client, sessionId, arch]);

  // A board the definition names that this host's QEMU does not list: kept, and marked as such.
  const kept = value && !machines.includes(value) ? [value] : [];
  const defaultLabel = defaultMachine ? `the platform’s default (${defaultMachine})` : 'the platform’s default';
  const title = machines.length
    ? `The boards this host's QEMU offers for ${arch}: qemu-system-${arch} -machine help.`
    : arch
      ? `This host has no list of boards for ${arch} (its qemu-system-${arch} is missing or did not answer): the platform’s default is used unless the definition names one.`
      : 'Pick an architecture first: the boards are the ones that architecture’s QEMU offers.';

  return (
    <label className={fieldClass}>
      <span>Machine type</span>
      <select
        aria-label={label}
        title={title}
        value={value}
        disabled={disabled}
        onChange={(event) => onChange?.(event.target.value)}
      >
        <option value="">{defaultLabel}</option>
        {kept.map((machine) => (
          <option key={machine} value={machine}>{`${machine} — not offered by this host's QEMU`}</option>
        ))}
        {machines.map((machine) => (
          <option key={machine} value={machine}>{machine}</option>
        ))}
      </select>
    </label>
  );
}
