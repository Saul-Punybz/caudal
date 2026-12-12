import { Link } from 'react-router-dom';
import type { Stream } from '../api';
import { formatBitrate } from '../bitrate';
import { formatCount, formatSeconds, summarizeTracks } from '../format';
import { LiveBadge } from './LiveBadge';
import { Thumbnail } from './Thumbnail';
import { useT } from '../i18n';

interface Props {
  stream: Stream;
  bitrate: number | null;
}

/** Right-hand summary for the row selected in the streams table. The
 * picture is the server's keyframe thumbnail, refreshed every few seconds
 * (a camera icon until the first one arrives); only the selected stream
 * gets one, so the dashboard asks for one picture at a time. The real
 * preview lives on the detail page's hls.js player. */
export function PreviewCard({ stream, bitrate }: Props) {
  const t = useT();
  return (
    <aside aria-label={t('Selected stream')} className="flex w-full flex-col gap-4 lg:w-[360px]">
      <div className="flex flex-col overflow-hidden rounded-lg bg-surface-container">
        <div className="relative">
          <Thumbnail key={stream.name} stream={stream.name} className="aspect-video w-full" />
          <LiveBadge live className="absolute left-3 top-3" />
        </div>
        <div className="flex flex-col gap-3 p-5">
          <div className="flex items-center gap-2">
            <h2 className="m-0 text-xl font-medium">{stream.name}</h2>
            <div className="flex-grow" />
            <Link
              to={`/streams/${encodeURIComponent(stream.name)}`}
              className="state-layer flex items-center gap-1 rounded-full px-3 py-2 text-sm font-semibold no-underline"
              style={{ minHeight: 40 }}
            >
              {t('Open')}
              <span className="ms text-lg" aria-hidden="true">
                arrow_forward
              </span>
            </Link>
          </div>
          <div className="num text-sm text-on-surface-variant">
            {summarizeTracks(stream.tracks)}
          </div>
          <div className="grid grid-cols-3 gap-2">
            <Stat label={t('Viewers')} value={formatCount(stream.stats.viewers)} />
            <Stat label={t('Bitrate')} value={formatBitrate(bitrate)} />
            <Stat label={t('Buffered')} value={formatSeconds(stream.stats.buffered_ms)} />
          </div>
        </div>
      </div>
    </aside>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="rounded-md bg-surface-container-high px-3 py-2.5">
      <div className="text-xs text-on-surface-variant">{label}</div>
      <div className="num text-xl font-medium">{value}</div>
    </div>
  );
}
