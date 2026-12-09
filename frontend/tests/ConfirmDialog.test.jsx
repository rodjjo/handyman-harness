import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor, act } from '@testing-library/react';
import ConfirmDialog, { useConfirmation } from '../src/ConfirmDialog.jsx';

/**
 * The app's one confirmation modal.
 *
 * Everything that asks "are you sure?" goes through this component: the browser's own
 * `confirm()`/`alert()` are never used, so these tests pin the contract callers rely on —
 * the promise answer, the safe default (Escape / the scrim / Cancel all decline), and the
 * `detail` block that shows what is about to be acted on.
 */

/** A minimal caller: a button that asks, and reports the answer. */
function Caller({ options, onAnswer }) {
  const { confirm, dialog } = useConfirmation();
  return (
    <div>
      {dialog}
      <button type="button" onClick={async () => onAnswer(await confirm(options))}>
        ask
      </button>
    </div>
  );
}

describe('ConfirmDialog', () => {
  afterEach(() => cleanup());

  it('renders the title, the message and the detail it is given', () => {
    render(
      <ConfirmDialog
        title="Stop bash-2?"
        message="The command and everything it started will be terminated."
        detail="sleep 300; echo done"
        confirmLabel="Stop job"
        danger
        onConfirm={() => {}}
        onCancel={() => {}}
      />,
    );
    const dialog = screen.getByRole('dialog', { name: 'Stop bash-2?' });
    expect(dialog).toHaveAttribute('aria-modal', 'true');
    expect(dialog).toHaveTextContent('will be terminated');
    expect(dialog.querySelector('.confirm__detail').textContent).toBe('sleep 300; echo done');
    expect(screen.getByRole('button', { name: 'Stop job' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeTruthy();
  });

  it('renders nothing when it is not open', () => {
    const { container } = render(<ConfirmDialog open={false} title="Nope" onConfirm={() => {}} onCancel={() => {}} />);
    expect(container.querySelector('.modal-overlay')).toBeNull();
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('resolves true on confirm and false on cancel, the scrim or Escape', async () => {
    const answers = [];
    render(
      <Caller
        options={{ title: 'Remove all goals', message: 'This cannot be undone.', confirmLabel: 'Remove all' }}
        onAnswer={(answer) => answers.push(answer)}
      />,
    );

    // Confirm.
    fireEvent.click(screen.getByRole('button', { name: 'ask' }));
    await screen.findByRole('dialog', { name: 'Remove all goals' });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Remove all' }));
    });
    await waitFor(() => expect(answers).toEqual([true]));

    // Cancel…
    fireEvent.click(screen.getByRole('button', { name: 'ask' }));
    await screen.findByRole('dialog', { name: 'Remove all goals' });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    });
    await waitFor(() => expect(answers).toEqual([true, false]));

    // …the scrim (clicking outside the panel)…
    fireEvent.click(screen.getByRole('button', { name: 'ask' }));
    await screen.findByRole('dialog', { name: 'Remove all goals' });
    await act(async () => {
      fireEvent.click(document.querySelector('.confirm__scrim'));
    });
    await waitFor(() => expect(answers).toEqual([true, false, false]));

    // …and Escape — the safe answers for a destructive prompt.
    fireEvent.click(screen.getByRole('button', { name: 'ask' }));
    await screen.findByRole('dialog', { name: 'Remove all goals' });
    await act(async () => {
      fireEvent.keyDown(window, { key: 'Escape' });
    });
    await waitFor(() => expect(answers).toEqual([true, false, false, false]));
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('asks only once at a time and closes after the answer', async () => {
    const confirmSpy = vi.fn();
    render(<Caller options={{ title: 'Stop bash-1?' }} onAnswer={confirmSpy} />);
    fireEvent.click(screen.getByRole('button', { name: 'ask' }));
    await screen.findByRole('dialog', { name: 'Stop bash-1?' });
    expect(screen.getAllByRole('dialog')).toHaveLength(1);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Confirm' }));
    });
    await waitFor(() => expect(confirmSpy).toHaveBeenCalledWith(true));
    expect(screen.queryByRole('dialog')).toBeNull();
  });
});
