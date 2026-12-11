import { useState, type FormEvent } from 'react';
import { addOmtOutput, listOmtOutputs, removeOmtOutput, totalDropped, type OmtOutput } from '../api';
import { usePolling } from '../hooks/usePolling';
import { formatCount } from '../format';
import { TallyChip } from './OmtSources';

/** "OMT output" in a stream's Outputs tab (docs/OMT.md): send this stream
 * out as an OMT source that vMix / OBS list as `<PC NAME> (<name>)`.
 * Enabling and disabling edit `[[omt.output]]` in the config file through
 * `POST/DELETE /api/v1/omt/outputs`. */
export function OmtOutputCard({ stream }: { stream: string }) {
  const { data, error } = usePolling(listOmtOutputs, 2000);
  const outputs = (data ?? []).filter((o) => o.stream === stream);

  return (
    <div className="flex flex-col gap-2">
      <div className="mt-1 text-xs font-semibold uppercase tracking-wide text-on-surface-variant">OMT output</div>
      {!data && error && <div className="text-xs text-error">{error.message}</div>}
      {outputs.map((o) => (
        <OutputRow key={o.name} output={o} />
      ))}
      {data && outputs.length === 0 && <EnableForm stream={stream} />}
    </div>
  );
}

function EnableForm({ stream }: { stream: string }) {
  const [name, setName] = useState(stream);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(e: FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await addOmtOutput({ stream, name: name.trim() });
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      onSubmit={(e) => void submit(e)}
      className="flex flex-col gap-2 rounded-md bg-surface-container-high px-4 py-3"
    >
      <div className="flex items-center gap-2">
        <label className="relative min-w-0 flex-grow">
          <span className="absolute -top-2 left-2.5 rounded-sm bg-surface-container-high px-1 text-xs text-on-surface-variant">
            Source name
          </span>
          <input
            type="text"
            value={name}
            onChange={(e) => setName(e.target.value)}
            aria-label="OMT source name"
            autoComplete="off"
            className="h-10 w-full min-w-0 rounded-sm border border-outline bg-transparent px-3 text-sm text-on-surface outline-none focus-visible:border-2 focus-visible:border-primary"
          />
        </label>
        <button
          type="submit"
          disabled={!name.trim() || busy}
          className="state-layer h-10 flex-shrink-0 rounded-full bg-primary px-5 text-sm font-semibold text-on-primary disabled:cursor-not-allowed disabled:opacity-50"
        >
          {busy ? 'Enabling…' : 'Enable'}
        </button>
      </div>
      <div className="text-xs text-on-surface-variant">
        Receivers (vMix, OBS) list it as <span className="num">&lt;PC NAME&gt; ({name.trim() || 'name'})</span>.
      </div>
      {error && (
        <div role="alert" className="text-xs text-error">
          {error}
        </div>
      )}
    </form>
  );
}

function OutputRow({ output }: { output: OmtOutput }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const st = output.status;

  async function disable() {
    setBusy(true);
    setError(null);
    try {
      await removeOmtOutput(output.stream, output.name);
    } catch (err) {
      setError((err as Error).message);
      setBusy(false);
    }
  }

  return (
    <div className="flex flex-col gap-2 rounded-md bg-surface-container-high py-2.5 pl-4 pr-2">
      <div className="flex items-center gap-3">
        <span className="ms text-on-surface-variant" aria-hidden="true">
          settings_input_antenna
        </span>
        <div className="min-w-0 flex-grow">
          <div className="truncate text-sm font-semibold" title={st?.full_name ?? undefined}>
            {st?.full_name ?? `<PC NAME> (${output.name})`}
          </div>
          <div className="num truncate text-xs text-on-surface-variant">{st?.url ?? 'starting…'}</div>
        </div>
        <button
          type="button"
          onClick={() => void disable()}
          disabled={busy}
          className="state-layer h-10 flex-shrink-0 rounded-full border border-outline bg-transparent px-4 text-sm font-semibold text-on-surface disabled:cursor-not-allowed disabled:opacity-50"
        >
          {busy ? 'Disabling…' : 'Disable'}
        </button>
      </div>
      {st && (
        <div aria-live="polite" className="flex flex-wrap items-center gap-2 text-xs text-on-surface-variant">
          <TallyChip tally={st.tally} />
          <span className="num">{formatCount(st.receivers)} receivers</span>
          <span aria-hidden="true">·</span>
          <span className="num">{formatCount(st.frames_sent)} frames sent</span>
          <span aria-hidden="true">·</span>
          <span className="num">{formatCount(totalDropped(st.dropped))} dropped</span>
        </div>
      )}
      {error && (
        <div role="alert" className="text-xs text-error">
          {error}
        </div>
      )}
    </div>
  );
}
