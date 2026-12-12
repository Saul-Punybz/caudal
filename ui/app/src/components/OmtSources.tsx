import { useEffect, useRef, useState, type FormEvent } from 'react';
import { Link } from 'react-router-dom';
import {
  addPull,
  listOmtSources,
  listPulls,
  listStreams,
  omtStreamName,
  removePull,
  totalDropped,
  type ConfigEntry,
  type OmtPullStatus,
  type OmtSource,
  type OmtTally,
} from '../api';
import { usePolling } from '../hooks/usePolling';
import { StatusChip } from './StatusChip';
import { formatCount } from '../format';
import { useT } from '../i18n';

const INPUT =
  'h-10 w-full min-w-0 rounded-sm border border-outline bg-transparent px-3 text-sm text-on-surface outline-none focus-visible:border-2 focus-visible:border-primary disabled:opacity-50';
const PRIMARY =
  'state-layer h-10 flex-shrink-0 rounded-full bg-primary px-5 text-sm font-semibold text-on-primary disabled:cursor-not-allowed disabled:opacity-50';
const OUTLINED =
  'state-layer h-10 flex-shrink-0 rounded-full border border-outline bg-transparent px-4 text-sm font-semibold text-on-surface disabled:cursor-not-allowed disabled:opacity-50';

/** OMT on the Ingest page (docs/OMT.md): the sources discovered on the
 * network, each one a click from becoming a pull, an "add by address"
 * form, and the configured OMT pulls with their live status. Adding and
 * removing edit the config file through `POST/DELETE /api/v1/pulls`. */
export function OmtSources() {
  const sources = usePolling(listOmtSources, 5000);
  const pulls = usePolling(listPulls, 3000);
  const omtPulls = (pulls.data ?? []).filter((p) => p.section === '[[omt.pull]]');
  const [notice, setNotice] = useState<string | null>(null);
  const t = useT();

  function pulledAs(s: OmtSource): string | undefined {
    return omtPulls.find((p) => p.url === s.name || p.url === s.url)?.stream;
  }

  return (
    <section aria-label="OMT" className="flex flex-col gap-3">
      <div>
        <h2 className="m-0 text-xl font-medium">{t('OMT sources on the network')}</h2>
        <p className="m-0 mt-1 text-sm text-on-surface-variant">
          {t('Open Media Transport senders (vMix, OBS, another Caudal) found over mDNS or the discovery server. Adding one pulls it into a Caudal stream by name, so it follows the source if its address changes.')}
        </p>
      </div>

      {notice && (
        <div role="status" className="rounded-md bg-tertiary-container px-4 py-2 text-sm text-on-tertiary-container">
          {notice}
        </div>
      )}

      <div className="flex flex-col overflow-hidden rounded-lg bg-surface-container-low">
        {!sources.data && sources.loading && (
          <div aria-live="polite" className="px-5 py-4 text-sm text-on-surface-variant">
            {t('Looking for OMT sources…')}
          </div>
        )}
        {!sources.data && sources.error && (
          <div role="alert" className="flex items-center gap-2 px-5 py-4 text-sm text-on-surface-variant">
            <span className="ms text-error" aria-hidden="true">
              error
            </span>
            {t('OMT discovery is not available: {error}', { error: sources.error.message })}
          </div>
        )}
        {sources.data && sources.data.length === 0 && (
          <div className="flex items-center gap-3 px-5 py-4 text-sm text-on-surface-variant">
            <span className="ms" aria-hidden="true">
              travel_explore
            </span>
            {t('No OMT sources found; check mDNS / firewall, or add by omt://host:port.')}
          </div>
        )}
        {sources.data?.map((s) => (
          <SourceRow key={s.name} source={s} pulledAs={pulledAs(s)} onAdded={setNotice} />
        ))}
      </div>

      <AddByAddress onAdded={setNotice} />

      {omtPulls.length > 0 && <OmtPullTable pulls={omtPulls} />}
    </section>
  );
}

function SourceRow({
  source,
  pulledAs,
  onAdded,
}: {
  source: OmtSource;
  pulledAs: string | undefined;
  onAdded: (msg: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const t = useT();
  return (
    <div className="flex flex-col gap-2 border-b border-outline-variant px-5 py-2.5 text-sm last:border-b-0">
      <div className="flex flex-wrap items-center gap-3" style={{ minHeight: 40 }}>
        <span className="ms text-on-surface-variant" aria-hidden="true">
          settings_input_antenna
        </span>
        <div className="min-w-0 flex-grow">
          <div className="truncate font-semibold" title={source.name}>
            {source.name}
          </div>
          <div className="num truncate text-xs text-on-surface-variant" title={source.url}>
            {source.url}
          </div>
        </div>
        {pulledAs ? (
          <StatusChip tone="neutral" icon="input" label={t('Pulled as {stream}', { stream: pulledAs })} />
        ) : (
          !open && (
            <button type="button" className={OUTLINED} onClick={() => setOpen(true)} aria-label={t('Add {name}', { name: source.name })}>
              {t('Add')}
            </button>
          )
        )}
      </div>
      {open && !pulledAs && (
        <PullForm
          defaultStream={omtStreamName(source.name)}
          submitLabel={t('Add pull')}
          onCancel={() => setOpen(false)}
          onSubmit={async (stream) => {
            await addPull({ stream, source: source.name });
            setOpen(false);
            onAdded(t('Pulling {what} into {stream}.', { what: source.name, stream }));
          }}
        />
      )}
    </div>
  );
}

/** Stream name (and optionally an address) plus submit; shows the
 * server's refusal inline. */
function PullForm({
  defaultStream,
  submitLabel,
  withAddress = false,
  onSubmit,
  onCancel,
}: {
  defaultStream: string;
  submitLabel: string;
  withAddress?: boolean;
  onSubmit: (stream: string, address: string) => Promise<void>;
  onCancel?: () => void;
}) {
  const [stream, setStream] = useState(defaultStream);
  const [address, setAddress] = useState('');
  const t = useT();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(e: FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await onSubmit(stream.trim(), address.trim());
      setAddress('');
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  }

  const ready = stream.trim() !== '' && (!withAddress || address.trim() !== '');
  return (
    <form className="flex flex-col gap-2" onSubmit={(e) => void submit(e)}>
      <div className="flex flex-wrap items-center gap-2">
        {withAddress && (
          <input
            type="text"
            value={address}
            onChange={(e) => setAddress(e.target.value)}
            placeholder="omt://host:port"
            aria-label={t('OMT address')}
            autoComplete="off"
            className={`${INPUT} num sm:max-w-xs`}
          />
        )}
        <input
          type="text"
          value={stream}
          onChange={(e) => setStream(e.target.value)}
          placeholder={t('stream name')}
          aria-label={t('Caudal stream name')}
          autoComplete="off"
          className={`${INPUT} sm:max-w-[16rem]`}
        />
        <button type="submit" className={PRIMARY} disabled={!ready || busy}>
          {busy ? t('Adding…') : submitLabel}
        </button>
        {onCancel && (
          <button type="button" className={OUTLINED} onClick={onCancel} disabled={busy}>
            {t('Cancel')}
          </button>
        )}
      </div>
      {error && (
        <div role="alert" className="text-xs text-error">
          {error}
        </div>
      )}
    </form>
  );
}

function AddByAddress({ onAdded }: { onAdded: (msg: string) => void }) {
  const t = useT();
  return (
    <div className="flex flex-col gap-2 rounded-lg bg-surface-container-low px-5 py-3">
      <div className="text-xs font-semibold uppercase tracking-wide text-on-surface-variant">{t('Add by address')}</div>
      <PullForm
        defaultStream=""
        submitLabel={t('Add')}
        withAddress
        onSubmit={async (stream, address) => {
          const url = address.startsWith('omt://') ? address : `omt://${address}`;
          await addPull({ stream, url });
          onAdded(t('Pulling {what} into {stream}.', { what: url, stream }));
        }}
      />
    </div>
  );
}

/** Configured OMT pulls with what the stream API reports for each: the
 * stream exists only while the pull has published it. */
function OmtPullTable({ pulls }: { pulls: ConfigEntry[] }) {
  const { data: streams } = usePolling(listStreams, 2000);
  const status = new Map<string, OmtPullStatus>();
  for (const s of streams ?? []) {
    if (s.omt?.pull) status.set(s.name, s.omt.pull);
  }
  const fps = useFps(status);
  const t = useT();

  return (
    <div role="table" aria-label={t('OMT pulls')} className="flex flex-col overflow-hidden rounded-lg bg-surface-container-low">
      <div
        role="row"
        className="grid grid-cols-[1fr_1.6fr_1fr_0.6fr_0.6fr_0.7fr_1fr_auto] gap-3 border-b border-outline-variant px-5 py-2 text-xs font-medium uppercase tracking-wide text-on-surface-variant"
      >
        <span role="columnheader">{t('Stream')}</span>
        <span role="columnheader">{t('Source')}</span>
        <span role="columnheader">{t('State')}</span>
        <span role="columnheader" className="text-right">
          {t('fps in')}
        </span>
        <span role="columnheader" className="text-right">
          {t('Drops')}
        </span>
        <span role="columnheader" className="text-right">
          {t('Reconnects')}
        </span>
        <span role="columnheader">{t('Tally')}</span>
        <span role="columnheader" className="sr-only">
          {t('Actions')}
        </span>
      </div>
      {pulls.map((p) => (
        <PullRow key={`${p.stream}-${p.url}`} pull={p} status={status.get(p.stream)} fps={fps.get(p.stream) ?? null} />
      ))}
    </div>
  );
}

/** Video frames per second for each pull, from successive `video_in`. */
function useFps(status: Map<string, OmtPullStatus>): Map<string, number> {
  const prev = useRef(new Map<string, { n: number; at: number }>());
  const [fps, setFps] = useState(new Map<string, number>());
  const key = [...status].map(([k, v]) => `${k}:${v.video_in}`).join(',');
  useEffect(() => {
    const now = Date.now();
    const next = new Map<string, number>();
    for (const [stream, st] of status) {
      const p = prev.current.get(stream);
      if (p && now > p.at && st.video_in >= p.n) next.set(stream, ((st.video_in - p.n) * 1000) / (now - p.at));
      prev.current.set(stream, { n: st.video_in, at: now });
    }
    setFps(next);
    // `key` changes exactly when a counter does.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);
  return fps;
}

function PullRow({ pull, status, fps }: { pull: ConfigEntry; status: OmtPullStatus | undefined; fps: number | null }) {
  const [confirm, setConfirm] = useState(false);
  const t = useT();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function remove() {
    setBusy(true);
    setError(null);
    try {
      await removePull(pull.stream, pull.url);
    } catch (err) {
      setError((err as Error).message);
      setBusy(false);
      setConfirm(false);
    }
  }

  return (
    <div role="row" className="border-b border-outline-variant px-5 py-2 text-sm last:border-b-0">
      <div className="grid grid-cols-[1fr_1.6fr_1fr_0.6fr_0.6fr_0.7fr_1fr_auto] items-center gap-3" style={{ minHeight: 40 }}>
        <span role="cell" className="truncate font-semibold" title={pull.stream}>
          {status ? <Link to={`/streams/${encodeURIComponent(pull.stream)}`}>{pull.stream}</Link> : pull.stream}
        </span>
        <span role="cell" className="num truncate text-on-surface-variant" title={pull.url}>
          {pull.url}
        </span>
        <span role="cell">
          {status?.connected ? (
            <StatusChip tone="primary" icon="radio_button_checked" label={t('Connected')} />
          ) : (
            <StatusChip tone="tertiary" icon="sync" label={t('Connecting')} spin />
          )}
        </span>
        <span role="cell" className="num text-right">
          {status && fps !== null ? fps.toFixed(1) : '—'}
        </span>
        <span role="cell" className="num text-right">
          {status ? formatCount(totalDropped(status.dropped)) : '—'}
        </span>
        <span role="cell" className="num text-right">
          {status ? formatCount(status.reconnects) : '—'}
        </span>
        <span role="cell">{status ? <TallyChip tally={status.tally} /> : '—'}</span>
        <span role="cell">
          <button
            type="button"
            className={OUTLINED}
            disabled={busy}
            onClick={() => (confirm ? void remove() : setConfirm(true))}
            onBlur={() => setConfirm(false)}
            aria-label={t(confirm ? 'Confirm removing {stream}' : 'Remove {stream}', { stream: pull.stream })}
          >
            {busy ? t('Removing…') : confirm ? t('Confirm') : t('Remove')}
          </button>
        </span>
      </div>
      {error && (
        <div role="alert" className="pb-1 text-xs text-error">
          {error}
        </div>
      )}
    </div>
  );
}

/** OMT tally (program / preview / neither), icon + word, never color alone. */
export function TallyChip({ tally }: { tally: OmtTally }) {
  const t = useT();
  if (tally.program) return <StatusChip tone="primary" icon="videocam" label={t('Program')} />;
  if (tally.preview) return <StatusChip tone="tertiary" icon="preview" label={t('Preview')} />;
  return <StatusChip tone="neutral" icon="videocam_off" label={t('Off air')} />;
}
