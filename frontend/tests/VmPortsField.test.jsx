import { useState } from 'react';
import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, act, within } from '@testing-library/react';

import VmPortsField, { portRows, portSpec, splitHost } from '../src/VmPortsField.jsx';

/**
 * The port mappings editor (`specs/qemu-vms-specs.md` §4.3), which the create form and the settings
 * dialog share.
 *
 * The component is **controlled**: the caller owns the list, so every test below drives it through a
 * caller that holds what `onChange` hands back — exactly what the create form does with the array it
 * sends to `createVm`. What is pinned here is the contract between them: the list that comes back is
 * always the **whole** list in the API's spelling, the `state` column exists only where the caller has
 * states to show, and `disabled` closes every door including the small modal's own Save.
 */

/// A machine's mappings as the **status** carries them: one of each state a manager reports.
const STATUS = [
  { host: '127.0.0.1:2222', to: 22, proto: 'tcp', state: 'pending' },
  { host: '0.0.0.0:8080', to: 80, proto: 'tcp', state: 'mapped' },
  { host: '127.0.0.1:5353', to: 53, proto: 'udp', state: 'failed: cannot bind 127.0.0.1:5353' },
];

/// The same three mappings as a **definition** carries them: what the create form holds, with no state
/// to show (the machine does not exist yet, so nothing has been bound).
const SPECS = ['2222:22', '0.0.0.0:8080:80', '5353:53/udp'];

const table = () => screen.getByRole('table', { name: 'Ports' });
const rowOf = (text) => within(table()).getByText(text).closest('tr');

/// The smallest possible caller: it holds the list `onChange` gives it, so the DOM updates the way it
/// will in the create form, and the spy sees the same value.
function show(initial = SPECS, props = {}) {
  const onChange = vi.fn();
  let setDisabled;
  function Caller() {
    const [ports, setPorts] = useState(initial);
    const [disabled, setOff] = useState(Boolean(props.disabled));
    setDisabled = setOff;
    return (
      <VmPortsField
        ports={ports}
        onChange={(specs) => {
          onChange(specs);
          setPorts(specs);
        }}
        disabled={disabled}
      />
    );
  }
  render(<Caller />);
  return { onChange, disable: () => act(() => setDisabled(true)) };
}

const addMapping = ({ address, host, guest, proto }) => {
  fireEvent.click(screen.getByLabelText('Add a port mapping'));
  if (address !== undefined) fireEvent.change(screen.getByLabelText('Bind address'), { target: { value: address } });
  fireEvent.change(screen.getByLabelText('Host port'), { target: { value: host } });
  fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: guest } });
  if (proto) fireEvent.change(screen.getByLabelText('Protocol'), { target: { value: proto } });
  fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));
};

afterEach(cleanup);

describe('VmPortsField', () => {
  it('shows the states the caller has, one per mapping', () => {
    show(STATUS);
    const rows = within(table()).getAllByRole('row');
    expect(rows).toHaveLength(4); // the header and three mappings
    expect(within(table()).getByText('127.0.0.1:2222')).toBeTruthy();
    expect(within(table()).getByText('pending')).toBeTruthy();
    expect(within(table()).getByText('mapped')).toBeTruthy();
    expect(within(table()).getByText('failed: cannot bind 127.0.0.1:5353')).toBeTruthy();
  });

  it('leaves the state column out when the caller has none to show', () => {
    // A machine that does not exist yet has no listeners, so the create form gets a four-column table
    // rather than a column of guesses — and a bare port still reads as the address it binds (`§4.3`).
    show(SPECS);
    expect(within(table()).queryByRole('columnheader', { name: 'State' })).toBeNull();
    expect(within(table()).getAllByRole('cell')).toHaveLength(12); // three rows of four
    expect(within(table()).getByText('127.0.0.1:2222')).toBeTruthy();
    expect(within(table()).queryByText('pending')).toBeNull();
  });

  it('carries what the mapping means as tooltips, not as a paragraph over the table', () => {
    // The operator reads the section once; a paragraph of prose above the table is space the table can
    // use (`§4.3`), so what the section is rides on its heading and each fact rides on its own column
    // header or field — and the small modal's fields explain themselves the same way.
    show(STATUS);
    expect(document.querySelector('.vm-ports__hint')).toBeNull();
    expect(document.querySelector('.vm__form-note')).toBeNull();
    expect(screen.getByRole('heading', { name: 'Ports' }).getAttribute('title')).toMatch(/harness binds/);
    expect(within(table()).getByRole('columnheader', { name: 'Host' }).getAttribute('title')).toMatch(/127\.0\.0\.1/);
    expect(within(table()).getByRole('columnheader', { name: 'Guest' }).getAttribute('title')).toMatch(/guest/i);
    expect(within(table()).getByRole('columnheader', { name: 'Protocol' }).getAttribute('title')).toBeTruthy();
    expect(within(table()).getByRole('columnheader', { name: 'State' }).getAttribute('title')).toMatch(/pending/);

    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    const bind = screen.getByLabelText('Bind address');
    expect(bind.getAttribute('title')).toMatch(/127\.0\.0\.1/);
    expect(bind.getAttribute('title')).toMatch(/0\.0\.0\.0/);
    expect(screen.getByLabelText('Host port').getAttribute('title')).toBeTruthy();
    expect(screen.getByLabelText('Guest port').getAttribute('title')).toBeTruthy();
    expect(screen.getByLabelText('Protocol').getAttribute('title')).toBeTruthy();
  });

  it('says so when there is nothing mapped', () => {
    show([]);
    expect(within(table()).getByText(/No mapped ports/)).toBeTruthy();
  });

  it('adds a mapping, opening the small modal on loopback with the two transports', () => {
    const { onChange } = show(SPECS);
    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    expect(screen.getByLabelText('Bind address').value).toBe('127.0.0.1');
    const protocol = screen.getByLabelText('Protocol');
    expect(protocol.value).toBe('tcp');
    expect(within(protocol).getByRole('option', { name: 'TCP' })).toBeTruthy();
    expect(within(protocol).getByRole('option', { name: 'UDP' })).toBeTruthy();

    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '18080' } });
    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '8080' } });
    fireEvent.change(protocol, { target: { value: 'udp' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));

    // The **whole** list comes back, in the spelling the API takes: loopback bare and `tcp` implied.
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith(['2222:22', '0.0.0.0:8080:80', '5353:53/udp', '18080:8080/udp']);
    const added = rowOf('127.0.0.1:18080');
    expect(within(added).getByText('8080')).toBeTruthy();
    expect(within(added).getByText('udp')).toBeTruthy();
  });

  it('edits a mapping in place, prefilled with what the row holds', () => {
    const { onChange } = show(SPECS);
    fireEvent.click(screen.getByLabelText('Edit 127.0.0.1:2222:22/tcp'));
    expect(screen.getByLabelText('Bind address').value).toBe('127.0.0.1');
    expect(screen.getByLabelText('Host port').value).toBe('2222');
    expect(screen.getByLabelText('Guest port').value).toBe('22');

    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '2022' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));

    // Replaced where it was: the other two keep their order.
    expect(onChange).toHaveBeenCalledWith(['2222:2022', '0.0.0.0:8080:80', '5353:53/udp']);
    expect(within(table()).getByText('2022')).toBeTruthy();
    expect(within(table()).queryByText('22')).toBeNull();
  });

  it('deletes a mapping and reports what is left', () => {
    const { onChange } = show(SPECS);
    fireEvent.click(screen.getByLabelText('Delete 0.0.0.0:8080:80/tcp'));
    expect(onChange).toHaveBeenCalledWith(['2222:22', '5353:53/udp']);
    expect(within(table()).queryByText('0.0.0.0:8080')).toBeNull();
  });

  it('refuses a row that is not a mapping at all, without reporting it', () => {
    const { onChange } = show(SPECS);
    addMapping({ host: '18080', guest: '' });
    expect(screen.getByRole('alert')).toHaveTextContent('A mapping needs a host port and a guest port.');
    expect(screen.getByLabelText('Bind address')).toBeTruthy(); // the small modal is still open
    expect(onChange).not.toHaveBeenCalled();
  });

  it('closes its own modal on Escape, and keeps the row it was writing out of the list', () => {
    const { onChange } = show(SPECS);
    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    fireEvent.change(screen.getByLabelText('Host port'), { target: { value: '18080' } });
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByLabelText('Bind address')).toBeNull();
    expect(onChange).not.toHaveBeenCalled();
  });

  it('blocks every door while disabled, including the small modal\'s Save', () => {
    const { onChange, disable } = show(SPECS);
    // Opened while the machine was stopped: the operator can still be typing when it starts.
    fireEvent.click(screen.getByLabelText('Add a port mapping'));
    expect(screen.getByLabelText('Bind address')).not.toBeDisabled();
    disable();

    expect(screen.getByLabelText('Add a port mapping')).toBeDisabled();
    expect(screen.getByLabelText('Edit 127.0.0.1:2222:22/tcp')).toBeDisabled();
    expect(screen.getByLabelText('Delete 127.0.0.1:2222:22/tcp')).toBeDisabled();
    expect(screen.getByLabelText('Bind address')).toBeDisabled();
    expect(screen.getByLabelText('Host port')).toBeDisabled();
    expect(screen.getByLabelText('Guest port')).toBeDisabled();
    expect(screen.getByLabelText('Protocol')).toBeDisabled();
    // A disabled Save cannot report anything, however the fields were filled.
    fireEvent.change(screen.getByLabelText('Guest port'), { target: { value: '22' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save mapping' }));
    expect(onChange).not.toHaveBeenCalled();
  });

  it('reads and writes the list spelling either way', () => {
    expect(portSpec({ address: '127.0.0.1', host: '2222', guest: '22', proto: 'tcp' })).toBe('2222:22');
    expect(portSpec({ address: '0.0.0.0', host: '8080', guest: '80', proto: 'tcp' })).toBe('0.0.0.0:8080:80');
    expect(portSpec({ address: '127.0.0.1', host: '5353', guest: '53', proto: 'udp' })).toBe('5353:53/udp');
    // Status objects and definition strings are the same *mappings* (a bare port is loopback, so the
    // address it reads back with is the one it binds, not the one it was written without)…
    const rows = portRows(STATUS);
    expect(portRows(SPECS).map(portSpec)).toEqual(rows.map(portSpec));
    // …and feeding its own rows back changes nothing, which is what lets a caller hold rows and keep
    // each mapping's state while the editor reports the list.
    const shape = (list) => list.map(({ key, ...row }) => row);
    expect(shape(portRows(rows))).toEqual(shape(rows));
    expect(splitHost('[::1]:2222')).toEqual({ address: '[::1]', port: '2222' });
    expect(portSpec({ address: '[::1]', host: '2222', guest: '22', proto: 'tcp' })).toBe('[::1]:2222:22');
  });
});
