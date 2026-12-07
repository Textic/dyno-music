<script setup lang="ts">
import { Calendar, ChevronDown, Disc3, Ellipsis, ListMusic, MicVocal } from "lucide-vue-next";
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import ArtistLinks from "@/main/components/ArtistLinks.vue";
import CoverImage from "@/main/components/CoverImage.vue";
import LyricsPanel from "@/main/components/LyricsPanel.vue";
import LikeButtons from "@/main/components/player/LikeButtons.vue";
import SeekBar from "@/main/components/player/SeekBar.vue";
import TransportControls from "@/main/components/player/TransportControls.vue";
import VolumeControl from "@/main/components/player/VolumeControl.vue";
import { browseRoute, currentTrackToMediaItem, queueEntryToMediaItem, trackArtistLinks } from "@/main/composables/useMedia";
import { resolveTrackYear } from "@/main/services/trackYear";
import { usePlayerStore } from "@/main/stores/player";
import { useUiStore } from "@/main/stores/ui";
import EmptyState from "@/main/components/brand/EmptyState.vue";

const player = usePlayerStore();
const ui = useUiStore();
const list = ref<HTMLElement | null>(null);

type Panel = "queue" | "lyrics" | "none";

/** The side panel shown ("Up next", lyrics or nothing); remembered between launches. */
const PANEL_KEY = "dyno.nowPlaying.panel";
function readPanel(): Panel {
  try {
    const stored = localStorage.getItem(PANEL_KEY);
    // Older versions only remembered whether "Up next" was hidden.
    if (localStorage.getItem("dyno.nowPlaying.showQueue") === "false" && !stored) return "none";
    return stored === "lyrics" || stored === "none" ? stored : "queue";
  } catch {
    return "queue";
  }
}
const panel = ref<Panel>(readPanel());
watch(panel, (next) => {
  try {
    localStorage.setItem(PANEL_KEY, next);
  } catch {
    // Not remembered; it still works for this session.
  }
});
const showPanel = computed(() => panel.value !== "none");

/** The panel button toggles its panel, or switches from the other one. */
function togglePanel(which: Panel): void {
  panel.value = panel.value === which ? "none" : which;
}

const currentIndex = computed(() => player.queue.findIndex((e) => e.selected));
const currentArtists = computed(() => (player.track && !player.state.isAd ? trackArtistLinks(player.track, player.queue) : []));
const currentItem = computed(() =>
  player.track && !player.state.isAd ? currentTrackToMediaItem(player.track, player.queue) : null,
);

const fetchedYear = ref<string | undefined>(undefined);
const displayYear = computed(() => (player.state.isAd ? undefined : (currentItem.value?.year ?? fetchedYear.value)));
let yearRequestId = 0;

watch(
  () => [ui.nowPlayingOpen, player.track?.videoId, currentItem.value?.year, currentItem.value?.album?.browseId, player.state.isAd] as const,
  async ([open, videoId, knownYear, albumBrowseId, isAd]) => {
    const reqId = ++yearRequestId;
    if (knownYear || !videoId || isAd) {
      fetchedYear.value = undefined;
      return;
    }
    if (!open) return;
    fetchedYear.value = undefined;
    const year = await resolveTrackYear(videoId, albumBrowseId);
    if (reqId === yearRequestId) fetchedYear.value = year;
  },
  { immediate: true },
);

function close(): void {
  ui.nowPlayingOpen = false;
}

/** Keeps the current track near the top while leaving previously played songs accessible above. */
async function scrollToCurrent(behavior: ScrollBehavior = "auto"): Promise<void> {
  await nextTick();
  const container = list.value;
  const active = container?.querySelector<HTMLElement>("[data-current='true']");
  if (!container || !active) return;
  const activeOffset = active.getBoundingClientRect().top - container.getBoundingClientRect().top + container.scrollTop;
  container.scrollTo({ top: Math.max(0, activeOffset - 72), behavior });
}

// Nothing left to show.
watch(
  () => player.track,
  (track) => {
    if (!track) close();
  },
);

watch(
  () => ui.nowPlayingOpen,
  (open) => {
    if (open && panel.value === "queue") void scrollToCurrent("auto");
  },
);

watch(panel, (next) => {
  if (next === "queue" && ui.nowPlayingOpen) void scrollToCurrent("auto");
});

watch(currentIndex, (next, prev) => {
  if (ui.nowPlayingOpen && panel.value === "queue" && next >= 0 && prev !== undefined && next !== prev) {
    void scrollToCurrent("smooth");
  }
});

const panelButton =
  "grid size-10 place-items-center rounded-full bg-black/30 text-ink-soft transition hover:bg-black/50 hover:text-ink";

function onKeydown(event: KeyboardEvent): void {
  if (event.key === "Escape" && ui.nowPlayingOpen && !ui.menu) close();
}
onMounted(() => window.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => window.removeEventListener("keydown", onKeydown));
</script>

<template>
  <Transition
    enter-active-class="transition duration-300 ease-out"
    leave-active-class="transition duration-200 ease-in"
    enter-from-class="translate-y-6 opacity-0"
    leave-to-class="translate-y-6 opacity-0"
  >
    <section
      v-if="ui.nowPlayingOpen && player.track"
      class="absolute inset-0 z-[35] flex overflow-hidden bg-night pt-14"
      aria-label="Now playing"
    >
      <!-- Its own, stronger take on the ambient background, with the same cross-fade between
           songs (see AmbientBackground). -->
      <div class="pointer-events-none absolute inset-0" aria-hidden="true">
        <div class="absolute inset-0 scale-125 opacity-70 blur-[100px] saturate-150">
          <Transition
            enter-active-class="z-[1] transition-opacity duration-[1600ms] ease-out"
            leave-active-class="transition-opacity duration-[1600ms] ease-in"
            enter-from-class="opacity-0"
            :leave-to-class="player.track.thumbnail ? '' : 'opacity-0'"
          >
            <img
              v-if="player.track.thumbnail"
              :key="player.track.thumbnail"
              :src="player.track.thumbnail"
              alt=""
              class="absolute inset-0 size-full object-cover"
            />
          </Transition>
        </div>
        <div class="absolute inset-0 bg-gradient-to-b from-black/30 via-black/40 to-black/80" />
      </div>

      <button
        class="absolute top-[4.5rem] left-5 z-10 grid size-10 place-items-center rounded-full bg-black/30 text-ink-soft transition hover:bg-black/50 hover:text-ink"
        aria-label="Close now playing"
        @click="close"
      >
        <ChevronDown class="size-5" />
      </button>

      <div
        class="relative flex min-w-0 flex-1 flex-col items-center justify-center gap-8 px-10 py-14"
        @contextmenu="currentItem && ui.openMenu($event, currentItem)"
      >
        <div class="absolute top-4 right-5 hidden gap-2 lg:flex">
          <button
            v-if="currentItem"
            :class="panelButton"
            aria-label="More options"
            title="More options"
            @click.stop="ui.openMenu($event, currentItem)"
          >
            <Ellipsis class="size-5" />
          </button>
          <button
            :class="[panelButton, panel === 'lyrics' && '!bg-white/15 !text-ink']"
            :aria-label="panel === 'lyrics' ? 'Hide lyrics' : 'Show lyrics'"
            :title="panel === 'lyrics' ? 'Hide lyrics' : 'Show lyrics'"
            :aria-pressed="panel === 'lyrics'"
            @click="togglePanel('lyrics')"
          >
            <MicVocal class="size-5" />
          </button>
          <button
            :class="[panelButton, panel === 'queue' && '!bg-white/15 !text-ink']"
            :aria-label="panel === 'queue' ? 'Hide up next' : 'Show up next'"
            :title="panel === 'queue' ? 'Hide up next' : 'Show up next'"
            :aria-pressed="panel === 'queue'"
            @click="togglePanel('queue')"
          >
            <ListMusic class="size-5" />
          </button>
        </div>
        <!-- The artwork itself plays and pauses, like a big play button. -->
        <button
          class="aspect-square w-[min(52vh,42vw)] overflow-hidden rounded-[2rem] bg-white/5 shadow-[0_40px_120px_-20px] shadow-shade/80 transition active:scale-[0.99]"
          :aria-label="player.isPlaying ? 'Pause' : 'Play'"
          :title="player.isPlaying ? 'Pause' : 'Play'"
          @click="player.toggle()"
        >
          <CoverImage :src="player.track.thumbnail" />
        </button>

        <div class="flex w-full max-w-xl flex-col items-center gap-1 text-center">
          <h1 class="line-clamp-2 text-3xl font-black tracking-tight xl:text-4xl">
            {{ player.state.isAd ? "Ad" : player.track.title }}
          </h1>
          <p class="truncate text-base text-ink-soft">
            <ArtistLinks v-if="currentArtists.length" :artists="currentArtists" />
            <template v-else>{{ player.artistNames }}</template>
          </p>
          <p
            v-if="player.track.album || displayYear"
            class="flex max-w-full items-center justify-center gap-1.5 truncate text-sm text-ink-faint"
          >
            <template v-if="player.track.album">
              <Disc3 class="size-3.5 shrink-0" />
              <RouterLink
                v-if="currentItem?.album?.browseId"
                :to="browseRoute(currentItem.album.browseId)"
                class="truncate hover:text-ink hover:underline"
              >
                {{ player.track.album }}
              </RouterLink>
              <span v-else class="truncate">{{ player.track.album }}</span>
              <template v-if="displayYear">
                <span aria-hidden="true">•</span>
                <span class="shrink-0 tabular-nums">{{ displayYear }}</span>
              </template>
            </template>
            <template v-else-if="displayYear">
              <Calendar class="size-3.5 shrink-0" />
              <span class="tabular-nums">{{ displayYear }}</span>
            </template>
          </p>
        </div>

        <div class="flex w-full max-w-xl flex-col items-center gap-4">
          <SeekBar large />
          <TransportControls large />
          <div class="flex items-center gap-6">
            <LikeButtons v-if="player.signedIn" />
            <VolumeControl />
          </div>
        </div>
      </div>

      <!-- Kept mounted on wide screens so opening and closing can animate its width: the artwork
           and controls glide to their new centre instead of jumping. -->
      <aside
        class="relative hidden shrink-0 overflow-hidden border-l bg-black/25 transition-[width,opacity,border-color] duration-500 ease-[cubic-bezier(0.22,1,0.36,1)] lg:block"
        :class="showPanel ? 'w-80 border-white/10 opacity-100 xl:w-96' : 'w-0 border-transparent opacity-0'"
        :inert="!showPanel"
        :aria-hidden="!showPanel"
        :aria-label="panel === 'lyrics' ? 'Lyrics' : 'Up next'"
      >
        <div
          class="flex h-full w-80 flex-col transition-transform duration-500 ease-[cubic-bezier(0.22,1,0.36,1)] xl:w-96"
          :class="showPanel ? 'translate-x-0' : 'translate-x-10'"
        >
          <header class="flex items-baseline justify-between gap-2 px-6 pt-6 pb-3">
            <h2 class="text-sm font-bold tracking-widest text-ink-faint uppercase">
              {{ panel === "lyrics" ? "Lyrics" : "Up next" }}
            </h2>
            <span v-if="panel === 'queue' && player.queue.length" class="text-xs text-ink-faint tabular-nums">
              {{ player.queue.length }} tracks
            </span>
          </header>
          <!-- Only looked up while shown, so nothing goes to LRCLIB unless lyrics are open. -->
          <LyricsPanel v-if="panel === 'lyrics'" />
          <EmptyState v-else-if="!player.queue.length" size="sm" mood="listening" title="Nothing queued" />
          <!-- Full queue kept intact so previously played tracks remain scrollable & clickable above. -->
          <ol v-else-if="panel === 'queue'" ref="list" class="flex-1 overflow-y-auto px-3 pb-6">
            <template v-for="(entry, i) in player.queue" :key="`${entry.index}-${entry.videoId}`">
              <li
                v-if="i === 0 && currentIndex > 0"
                role="presentation"
                class="px-3 pt-1 pb-1.5 text-[11px] font-semibold tracking-wider text-ink-faint/80 uppercase"
              >
                Previously played
              </li>
              <li
                v-if="i === currentIndex && currentIndex > 0"
                role="presentation"
                class="mt-2 border-t border-white/10 px-3 pt-3 pb-1.5 text-[11px] font-semibold tracking-wider text-ink-faint/80 uppercase"
              >
                Now playing
              </li>
              <li
                :data-current="entry.selected || undefined"
                class="queue-item group flex items-center gap-3 rounded-xl px-3 py-2 transition hover:bg-white/[0.07]"
                :class="[entry.selected && 'bg-white/10', currentIndex > 0 && i < currentIndex && 'opacity-60 hover:opacity-100']"
                :style="{ animationDelay: `${Math.min(Math.abs(i - Math.max(currentIndex, 0)), 12) * 30}ms` }"
                @dblclick="player.queuePlay(entry.index)"
                @contextmenu="ui.openMenu($event, queueEntryToMediaItem(entry), { queueIndex: entry.index })"
              >
                <button
                  class="relative size-11 shrink-0 overflow-hidden rounded-lg bg-white/5"
                  :aria-label="`Play ${entry.title}`"
                  @click="player.queuePlay(entry.index)"
                >
                  <CoverImage :src="entry.thumbnail" lazy />
                </button>
                <div class="min-w-0 flex-1">
                  <p class="truncate text-sm font-medium" :class="entry.selected && 'text-accent-soft'">{{ entry.title }}</p>
                  <p class="truncate text-xs text-ink-faint">
                    <ArtistLinks v-if="entry.artistLinks?.length" :artists="entry.artistLinks" />
                    <template v-else>{{ entry.artists }}</template>
                  </p>
                </div>
                <span class="text-[11px] text-ink-faint tabular-nums group-hover:hidden">{{ entry.duration }}</span>
                <button
                  class="hidden size-7 place-items-center rounded-full text-ink-faint hover:bg-white/10 hover:text-ink group-hover:grid"
                  aria-label="More options"
                  @click.stop="ui.openMenu($event, queueEntryToMediaItem(entry), { queueIndex: entry.index })"
                >
                  <Ellipsis class="size-3.5" />
                </button>
              </li>
            </template>
          </ol>
        </div>
      </aside>
    </section>
  </Transition>
</template>

<style scoped>
.queue-item {
  animation: queue-in 420ms cubic-bezier(0.22, 1, 0.36, 1) both;
}

@keyframes queue-in {
  from {
    opacity: 0;
    transform: translateX(16px);
  }
}
</style>
