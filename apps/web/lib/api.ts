import { createClient } from '@cubo/core';

/** Same-origin API (Vercel, Vite dev, or Core's browser gateway). */
export const API_BASE = '';

export function apiUrl(path: string): string {
  return `${API_BASE}${path}`;
}

let staleListener: ((path: string) => void) | null = null;

/** Called when Core served an old catalog answer while fetching a new one. */
export function onStaleAnswer(listener: (path: string) => void): void {
  staleListener = listener;
}

export const catalog = createClient({
  baseUrl: API_BASE,
  onStale: (path) => staleListener?.(path),
});
