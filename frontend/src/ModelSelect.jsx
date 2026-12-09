// The model selector in the conversation input area.
//
// A model is only half a route: the harness can talk to many OpenAI-compatible **providers**, and
// the same model id may exist on more than one. So the control is a **tree in one `<select>`** —
// one `<optgroup>` per provider, its models inside — which keeps the composer toolbar exactly the
// size it was and stays keyboard-accessible.
//
// There is deliberately **no "Default"**: the harness keeps no default model, so a session with no
// route cannot run a turn. The empty option is a prompt ("Pick a model…"), and picking one records
// the whole (`provider`, `model`) pair.

/// The separator between the two halves in an option's value. It cannot appear in a provider id or
/// in a model id, so the pair round-trips exactly.
const ROUTE_SEPARATOR = '\u0000';

function routeValue(provider, model) {
  return provider && model ? `${provider}${ROUTE_SEPARATOR}${model}` : '';
}

function splitRoute(value) {
  const at = value.indexOf(ROUTE_SEPARATOR);
  if (at < 0) return ['', ''];
  return [value.slice(0, at), value.slice(at + 1)];
}

export default function ModelSelect({ provider, model, providers = [], onRouteChange, disabled }) {
  const groups = Array.isArray(providers) ? providers : [];
  const selected = routeValue(provider, model);

  // Keep the session's current route visible even when no provider advertises it any more (a
  // deleted provider, a model the endpoint stopped listing): the control must never silently
  // change what the session runs on.
  const listed = groups.some((p) => p.id === provider && (p.models || []).some((m) => m.id === model));
  const stale = Boolean(provider) && Boolean(model) && !listed;

  return (
    <label className="model-select">
      <span className="model-select__label">Model</span>
      <select
        className="model-select__input"
        value={selected}
        disabled={disabled}
        onChange={(event) => {
          const [nextProvider, nextModel] = splitRoute(event.target.value);
          onRouteChange(nextProvider, nextModel);
        }}
      >
        <option value="">Pick a model…</option>
        {stale && (
          <optgroup label={`${provider} (not listed)`}>
            <option value={selected}>{model}</option>
          </optgroup>
        )}
        {groups.map((p) => {
          const models = p.models || [];
          if (models.length === 0) return null;
          return (
            <optgroup key={p.id} label={p.label || p.id}>
              {models.map((m) => (
                <option key={`${p.id}${ROUTE_SEPARATOR}${m.id}`} value={routeValue(p.id, m.id)}>
                  {m.id}
                </option>
              ))}
            </optgroup>
          );
        })}
      </select>
    </label>
  );
}
