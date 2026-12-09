// A turn the user stopped before the agent finished. Labels the part so
// the user can recall they interrupted it (not that the agent failed).
function StoppedRow({ className }) {
  return (
    <li className={className} role="note">
      <div className="msg__bubble">⏹ Stopped by you</div>
    </li>
  );
}

export default StoppedRow;
