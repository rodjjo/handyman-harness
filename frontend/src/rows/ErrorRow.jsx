import { TurnActions } from './TurnActions.jsx';

/// The `error` row: the failure text the harness reported, and its copy affordance.
function ErrorRow({ className, text }) {
  return (
    <li className={className}>
      <div className="msg__bubble">{text}</div>
      <TurnActions text={text} label="Copy this error" />
    </li>
  );
}

export default ErrorRow;
