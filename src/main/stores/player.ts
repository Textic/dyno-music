import { defineStore } from "pinia";
import { computed, ref, watch } from "vue";
import { clearCache } from "@/main/services/cache";
import { SHUFFLE_PARAMS } from "@/main/services/music";
import * as api from "@/shared/api";
import type { MediaItem, QueueEntry } from "@/shared/innertube/model";
import {
  IDLE_STATE,
  type LikeStatus,
  type LogEntry,
  type PlayerCommand,
  type PlayerState,
  type SessionInfo,
} from "@/shared/types";

/**
 * The last song shown, kept across launches. YouTube Music takes a few seconds to load and then
 * restores the song it was on, paused; showing that one meanwhile beats "Nothing playing".
 */
const LAST_KEY = "dyno.lastPlayerState";

function readLast(): PlayerState | null {
  try {
    const raw = localStorage.getItem(LAST_KEY);
    if (!raw) return null;
    const last = JSON.parse(raw) as PlayerState;
    return last.track ? { ...last, status: "paused", positionSec: 0, isAd: false } : null;
  } catch {
    return null;
  }
}

/** How long the remembered song may stay up while the page reports nothing playing yet. */
const PLACEHOLDER_FOR_MS = 15_000;

let lastSaved = "";
function saveLast(state: PlayerState): void {
  if (!state.track || state.isAd) return;
  // Only when the song or its details change, not on every position update.
  const { positionSec: _position, status: _status, ...lasting } = state;
  const raw = JSON.stringify(lasting);
  if (raw === lastSaved) return;
  lastSaved = raw;
  try {
    localStorage.setItem(LAST_KEY, raw);
  } catch {
    // Not remembered; the next launch shows "Nothing playing" for a moment.
  }
}

/** Mirror of the hidden player, kept up to date from Rust's player://* events. */
export const usePlayerStore = defineStore("player", () => {
  const state = ref<PlayerState>(IDLE_STATE);
  /** performance.now() when `state` arrived, to interpolate the position in between updates. */
  const stateReceivedAt = ref(performance.now());
  const session = ref<SessionInfo | null>(null);
  const signingIn = ref(false);
  const queue = ref<QueueEntry[]>([]);

  const track = computed(() => state.value.track);
  const isPlaying = computed(() => state.value.status === "playing" || state.value.status === "buffering");
  const artistNames = computed(() => track.value?.artists.map((a) => a.name).join(", ") ?? "");
  const signedIn = computed(() => session.value?.loggedIn === true);

  // Cached pages belong to the account that loaded them; flush synchronously before views reload.
  watch(
    session,
    (next, previous) => {
      if (previous && next && previous.loggedIn !== next.loggedIn) clearCache();
    },
    { flush: "sync" },
  );

  /** While set, an empty state from the page doesn't replace the remembered song yet. */
  let placeholderUntil = 0;

  function setState(next: PlayerState): void {
    if (!next.track && performance.now() < placeholderUntil) return;
    placeholderUntil = 0;
    state.value = next;
    stateReceivedAt.value = performance.now();
    saveLast(next);
  }

  /** UI messages go to the devtools console and the `tauri dev` terminal. */
  function log({ level, message }: LogEntry): void {
    console[level](`[dyno] ${message}`);
    api.uiLog(level, message).catch(() => {});
  }

  /** Sends a command, logging failures instead of throwing at the caller. */
  async function command(cmd: PlayerCommand): Promise<void> {
    try {
      await api.playerCmd(cmd);
    } catch (err) {
      log({ level: "error", message: String(err) });
    }
  }

  let started = false;
  async function start(): Promise<void> {
    if (started) return;
    started = true;
    await Promise.all([
      api.onSession((next) => (session.value = next)),
      api.onState(setState),
      api.onQueue((next) => (queue.value = next)),
      api.onLog((entry) => console[entry.level](`[dyno bridge] ${entry.message}`)),
    ]);
    const snapshot = await api.getSnapshot();
    session.value = snapshot.session;
    // Rust restores the last track & queue from playback.json; fall back to localStorage only
    // on the first launch after upgrading from a version that didn't persist the queue yet.
    const placeholder = !snapshot.state.track ? readLast() : null;
    if (placeholder) {
      state.value = placeholder;
      stateReceivedAt.value = performance.now();
      placeholderUntil = performance.now() + PLACEHOLDER_FOR_MS;
    } else {
      setState(snapshot.state);
    }
    queue.value = snapshot.queue ?? [];
  }

  async function signIn(): Promise<void> {
    signingIn.value = true;
    try {
      await api.signIn();
      log({ level: "info", message: "Signed in" });
    } catch (err) {
      log({ level: "warn", message: `Sign-in: ${err}` });
    } finally {
      signingIn.value = false;
    }
  }

  /**
   * Plays an item. `context` is the album or playlist it was picked from, so playback carries on
   * through the rest of that list.
   */
  function play(item: MediaItem, context?: string): Promise<void> {
    if (item.videoId) {
      return command({
        type: "watch",
        videoId: item.videoId,
        playlistId: context ?? item.playlistId,
        seed: {
          title: item.title,
          subtitle: item.subtitle,
          artists: item.artists,
          album: item.album,
          year: item.year,
          thumbnail: item.thumbnail,
          duration: item.duration,
        },
      });
    }
    if (item.playlistId) return command({ type: "watch", playlistId: item.playlistId });
    return Promise.resolve();
  }

  function playList(playlistId: string, options: { shuffle?: boolean } = {}): Promise<void> {
    return command({ type: "watch", playlistId, params: options.shuffle ? SHUFFLE_PARAMS : null });
  }

  function addToQueue(item: MediaItem, next: boolean): Promise<void> {
    return command({ type: "queueAdd", videoId: item.videoId, playlistId: item.videoId ? null : item.playlistId, next });
  }

  return {
    state,
    stateReceivedAt,
    session,
    signingIn,
    queue,
    track,
    isPlaying,
    artistNames,
    signedIn,
    start,
    signIn,
    log,
    play,
    playList,
    addToQueue,
    toggle: () => {
      if (!queue.value.length && state.value.track?.videoId) {
        return command({ type: "watch", videoId: state.value.track.videoId });
      }
      return command({ type: "toggle" });
    },
    next: () => command({ type: "next" }),
    previous: () => command({ type: "previous" }),
    seek: (positionSec: number) => command({ type: "seek", positionSec }),
    setVolume: (value: number) => command({ type: "volume", value }),
    setMuted: (muted: boolean) => command({ type: "mute", muted }),
    cycleRepeat: () => command({ type: "repeat" }),
    shuffle: () => command({ type: "shuffle" }),
    like: (status: LikeStatus) => command({ type: "like", status }),
    queuePlay: (index: number) => command({ type: "queuePlay", index }),
    queueMove: (from: number, to: number) => command({ type: "queueMove", from, to }),
    queueRemove: (index: number) => command({ type: "queueRemove", index }),
  };
});
