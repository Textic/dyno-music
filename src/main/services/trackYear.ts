// Resolves song release years on demand with in-memory caching and request deduplication.
//
// Prefers the album's release year (the actual discographic release year, even for older catalog
// tracks uploaded to YouTube years later) and falls back to `/player` metadata for videos/singles.

import { browse } from "@/main/services/music";
import { ytmApi } from "@/shared/api";
import type { MediaItem } from "@/shared/innertube/model";
import { extractYear } from "@/shared/innertube/parsers";

const albumYears = new Map<string, string | null>();
const albumInFlight = new Map<string, Promise<string | undefined>>();

const trackYears = new Map<string, string | null>();
const trackInFlight = new Map<string, Promise<string | undefined>>();

/** Looks up the release year of an album/single page, reusing the app's browse cache. */
export async function resolveAlbumYear(albumBrowseId: string): Promise<string | undefined> {
  if (!albumBrowseId) return undefined;
  const cached = albumYears.get(albumBrowseId);
  if (cached !== undefined) return cached ?? undefined;

  const existing = albumInFlight.get(albumBrowseId);
  if (existing) return existing;

  const req = browse(albumBrowseId)
    .then((page) => {
      const year = page.header?.year ?? extractYear(page.header?.subtitle);
      albumYears.set(albumBrowseId, year ?? null);
      return year;
    })
    .catch(() => undefined)
    .finally(() => {
      albumInFlight.delete(albumBrowseId);
    });

  albumInFlight.set(albumBrowseId, req);
  return req;
}

/** Extracts the original release year from an InnerTube `/player` response. */
export function extractYearFromPlayerResponse(raw: unknown): string | undefined {
  const data = raw as {
    videoDetails?: { shortDescription?: string };
    microformat?: {
      microformatDataRenderer?: { publishDate?: string; uploadDate?: string };
      playerMicroformatRenderer?: { publishDate?: string; uploadDate?: string };
    };
  };
  const desc = data?.videoDetails?.shortDescription ?? "";
  // Auto-generated YouTube Music art tracks embed "Released on: YYYY-MM-DD" and phonogram notices.
  const released = desc.match(/Released on:\s*(19\d{2}|20\d{2})\b/i)?.[1];
  if (released) return released;
  const copyright = desc.match(/[℗©]\s*(19\d{2}|20\d{2})\b/)?.[1];
  if (copyright) return copyright;

  const mf = data?.microformat?.microformatDataRenderer ?? data?.microformat?.playerMicroformatRenderer;
  return extractYear(mf?.publishDate) ?? extractYear(mf?.uploadDate);
}

/** Resolves the release year for a single track (used by NowPlaying when queue metadata lacked it). */
export async function resolveTrackYear(videoId: string, albumBrowseId?: string): Promise<string | undefined> {
  if (!videoId) return undefined;
  const cached = trackYears.get(videoId);
  if (cached !== undefined) return cached ?? undefined;

  const existing = trackInFlight.get(videoId);
  if (existing) return existing;

  const req = (async () => {
    if (albumBrowseId) {
      const fromAlbum = await resolveAlbumYear(albumBrowseId);
      if (fromAlbum) {
        trackYears.set(videoId, fromAlbum);
        return fromAlbum;
      }
    }
    try {
      const raw = await ytmApi("player", { videoId });
      const year = extractYearFromPlayerResponse(raw);
      trackYears.set(videoId, year ?? null);
      return year;
    } catch {
      return undefined;
    }
  })().finally(() => {
    trackInFlight.delete(videoId);
  });

  trackInFlight.set(videoId, req);
  return req;
}

/**
 * Fills missing `item.year` values on artist/playlist track lists in the background by resolving
 * unique album browseIds with bounded concurrency.
 */
export async function enrichTrackYears(
  items: MediaItem[],
  options: { limit?: number; concurrency?: number; isCancelled?: () => boolean } = {},
): Promise<void> {
  const { limit = 15, concurrency = 4, isCancelled } = options;
  const byAlbum = new Map<string, MediaItem[]>();

  for (const item of items) {
    if (item.year || !item.album?.browseId) continue;
    const id = item.album.browseId;
    const cached = albumYears.get(id);
    if (cached) {
      item.year = cached;
      continue;
    }
    if (cached === null) continue;
    let group = byAlbum.get(id);
    if (!group) {
      if (byAlbum.size >= limit) continue;
      group = [];
      byAlbum.set(id, group);
    }
    group.push(item);
  }

  const queue = [...byAlbum.entries()];
  if (!queue.length) return;

  let cursor = 0;
  async function worker(): Promise<void> {
    while (cursor < queue.length) {
      if (isCancelled?.()) return;
      const [albumId, targets] = queue[cursor++];
      const year = await resolveAlbumYear(albumId);
      if (isCancelled?.() || !year) continue;
      for (const item of targets) {
        if (!item.year) item.year = year;
      }
    }
  }

  await Promise.all(Array.from({ length: Math.min(concurrency, queue.length) }, worker));
}
