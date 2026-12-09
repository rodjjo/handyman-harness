import Markdown from '../Markdown.jsx';
import { TurnActions } from './TurnActions.jsx';

/// The `content` row: the assistant's prose reply, and the copy affordance under the bubble.
function ContentRow({ className, text }) {
  return (
    <li className={className}>
      <div className="msg__bubble">
        <Markdown>{text}</Markdown>
      </div>
      <TurnActions text={text} label="Copy this reply" />
    </li>
  );
}

export default ContentRow;
