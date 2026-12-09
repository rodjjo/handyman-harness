// Shared VM vocabulary: the small pure helpers the VM surfaces all render with.
//
// They lived inside `VmModal.jsx` while that file was the only surface; the front end is being split
// into the dialogs the spec asks for (`specs/virtual-machine-front-end.md`), so the pieces every one of
// them needs — how a machine's media reads, how its ports read and are written, why it failed, and what
// its network is doing — have a module of their own.

/// Bytes as a person reads them. A disk is the one figure an operator compares at a glance (the
/// machine's target disk against the base image it overlays), so it is shown in GB.
export function formatBytes(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n <= 0) return '—';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 10 || unit === 0 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

/// The selected machine's network, as one line: its two addresses, the built-in NAT table's summary
/// and the IPv6 counters the relay keeps (`specs/qemu-vms-specs.md` §4.7, §4.10). `null` when the
/// machine has no network detail (it is not running, or its network is not the harness's).
export function formatNetwork(vm) {
  const detail = vm?.network_detail;
  if (!detail) return null;
  const relay = detail.relay ?? {};
  const nat = relay.nat ?? {};
  const parts = [];
  if (vm.ip6) parts.push(vm.ip6);
  if (vm.ip) parts.push(vm.ip);
  parts.push(`nat ${nat.total ?? 0} (tcp ${nat.tcp ?? 0}/udp ${nat.udp ?? 0}, in ${nat.inbound ?? 0}/out ${nat.outbound ?? 0}, ${nat.packets ?? 0} pkts/${nat.bytes ?? 0} B)`);
  parts.push(`v6 ra ${relay.ra_sent ?? 0}/ns ${relay.ns_answered ?? 0}/na ${relay.na_sent ?? 0}/ptb ${relay.ptb_sent ?? 0}`);
  return `${detail.mode ?? 'network'} ${parts.join(' · ')}`;
}

/// The port mappings of one machine as the **Ports field** writes them (`§4.3`): one
/// `[addr:]port:guestport[/proto]` line each, which is the spelling the API's `ports` list takes — so
/// what the field shows is exactly what it sends.
export function formatPortSpecs(ports) {
  if (!Array.isArray(ports)) return '';
  return ports.map((port) => `${port.host}:${port.to}/${port.proto}`).join('\n');
}

/// The Ports field's text as the list the API takes: one mapping per line, blank lines dropped.
export function parsePortSpecs(text) {
  return String(text ?? '')
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line !== '');
}

/// The forwarded ports of one machine as `8080→80/tcp (open)`, or a dash when it has none.
export function formatPorts(ports) {
  if (!Array.isArray(ports) || ports.length === 0) return 'no ports';
  return ports
    .map((port) => `${port.host}→${port.to}/${port.proto}${port.state ? ` (${port.state})` : ''}`)
    .join(', ');
}

/// How the manager's failure note is shaped: "the machine exited with …; the last output was: <the
/// machine's own log>". The row shows the reason; the pane shows the log it points at.
const FAILURE_OUTPUT = '; the last output was: ';

/// Why a machine failed, without the log tail (`""` when there is no note).
export function failureReason(error) {
  const text = String(error ?? '').trim();
  const at = text.indexOf(FAILURE_OUTPUT);
  return at === -1 ? text : text.slice(0, at).trim();
}

/// The machine's own last words — QEMU's stderr — when the note carries them.
export function failureOutput(error) {
  const text = String(error ?? '');
  const at = text.indexOf(FAILURE_OUTPUT);
  return at === -1 ? '' : text.slice(at + FAILURE_OUTPUT.length).trim();
}

/// What a machine is made of: the base image it overlays, or the installer it boots from.
///
/// An **installation image inside the workspace** (`§1.4`) is what it boots from when it names one —
/// it wins over the medium the recipe picked, so the row says the thing the machine will actually
/// attach rather than the thing underneath it.
export function vmMedia(vm) {
  if (vm.installer_path) return vm.installer_path;
  if (vm.image) return vm.image;
  if (vm.installer) return vm.installer;
  return 'no media';
}

/// Whether an architecture is one whose bus carries a TPM (`§3.7`).
///
/// The guest sees QEMU's `tpm-tis`, which the x86 machines have and the others do not, so the dialog
/// offers the checkbox exactly where the backend would accept it — and the backend refuses it anyway,
/// so a hand-written request cannot get past this.
export function isX86Arch(arch) {
  return /^(x86_64|amd64|x86-64|x64|i386|i686|x86|ia32)$/i.test(String(arch ?? '').trim());
}
