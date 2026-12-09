// The disclosure caret shared by the collapsible rows. CSS flips it when the parent
// `<details>` is open, so no component state is needed.
export function Caret() {
  return <span className="msg__caret" aria-hidden="true" />;
}
