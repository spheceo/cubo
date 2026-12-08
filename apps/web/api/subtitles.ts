import type { IncomingMessage, ServerResponse } from 'node:http';
import { proxyPath, requestUrl, sendJson } from './_shared.js';

/** Subtitle lookups for one title — the only request shape Cubo makes. */
const ALLOWED_PATH = /^subtitles\/(movie|series)\/tt\d+(:\d+:\d+)?(\/[\w=.-]+)?\.json$/;

function subtitleHints(params: URLSearchParams): string[] {
  const parts: string[] = [];
  const videoHash = params.get('videoHash');
  if (videoHash && /^[0-9a-f]{16}$/i.test(videoHash)) {
    parts.push(`videoHash=${videoHash.toLowerCase()}`);
  }
  const videoSize = params.get('videoSize');
  if (videoSize && /^\d+$/.test(videoSize)) {
    parts.push(`videoSize=${videoSize}`);
  }
  const filename = params.get('filename');
  if (
    filename &&
    filename.length <= 240 &&
    !filename.includes('/') &&
    !filename.includes('\\') &&
    !filename.includes('..') &&
    !/[\x00-\x1f\x7f-\x9f]/.test(filename)
  ) {
    parts.push(`filename=${encodeURIComponent(filename)}`);
  }
  return parts;
}

export default async function handler(req: IncomingMessage, res: ServerResponse) {
  const { path, params } = proxyPath(requestUrl(req));
  if (!ALLOWED_PATH.test(path)) {
    return sendJson(res, 404, { error: 'Unknown subtitle endpoint' });
  }
  const hints = subtitleHints(params);
  const upstreamPath =
    hints.length > 0 && path.endsWith('.json') && path.split('/').length === 3
      ? `${path.slice(0, -5)}/${hints.join('&')}.json`
      : path;

  try {
    const upstream = await fetch(`https://opensubtitles-v3.strem.io/${upstreamPath}`);
    const data: unknown = await upstream.json();
    sendJson(res, upstream.status, data, 21_600);
  } catch {
    sendJson(res, 502, { error: 'Subtitle service unavailable' });
  }
}
