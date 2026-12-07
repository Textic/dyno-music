<script setup lang="ts">
import { Music, Play, Radio, Shuffle } from "lucide-vue-next";
import { computed, onBeforeUnmount, onMounted, ref } from "vue";
import { useRoute } from "vue-router";
import ArtistLinks from "@/main/components/ArtistLinks.vue";
import MediaShelf from "@/main/components/MediaShelf.vue";
import TrackList from "@/main/components/TrackList.vue";
import { useInfiniteScroll } from "@/main/composables/useInfiniteScroll";
import { browse, browseMore } from "@/main/services/music";
import { enrichTrackYears } from "@/main/services/trackYear";
import { usePlayerStore } from "@/main/stores/player";
import type { BrowsePage } from "@/shared/innertube/model";
import EmptyState from "@/main/components/brand/EmptyState.vue";

const route = useRoute();
const player = usePlayerStore();

const browseId = computed(() => String(route.params.id));
const params = computed(() => (typeof route.query.params === "string" ? route.query.params : undefined));
const autoplay = computed(() => route.query.autoplay === "1");

const page = ref<BrowsePage | null>(null);
const loading = ref(true);
const error = ref<string | null>(null);
const showFullDescription = ref(false);
let didAutoplay = false;

const header = computed(() => page.value?.header);
/** Albums and playlists show their tracks as the main list; it is always the first shelf. */
const isTrackPage = computed(() => header.value?.kind === "album" || header.value?.kind === "playlist");
const trackShelf = computed(() => (isTrackPage.value ? page.value?.shelves[0] : undefined));
const otherShelves = computed(() => (trackShelf.value ? page.value!.shelves.slice(1) : (page.value?.shelves ?? [])));
const firstPlayableTrack = computed(() => trackShelf.value?.items.find((t) => Boolean(t.videoId)));
const canPlay = computed(() => Boolean(header.value?.playlistId || firstPlayableTrack.value));
/** Show per-track release years on Artist pages and Artist "See all" song lists (albums already show one year in the header). */
const showTrackYears = computed(
  () =>
    header.value?.kind === "artist" ||
    (header.value?.kind === "playlist" && Boolean(trackShelf.value?.items.some((i) => Boolean(i.plays && i.album?.browseId)))),
);

let enrichGeneration = 0;
function hydrateTrackYears(target: BrowsePage | null): void {
  if (!target) return;
  const isArtistSongs =
    target.header?.kind === "artist" ||
    (target.header?.kind === "playlist" &&
      Boolean(target.shelves[0]?.items.some((i) => Boolean(i.plays && i.album?.browseId))));
  if (!isArtistSongs) return;
  const listItems = target.shelves.filter((s) => s.style === "list").flatMap((s) => s.items);
  if (!listItems.length) return;
  const gen = ++enrichGeneration;
  void enrichTrackYears(listItems, {
    limit: 15,
    isCancelled: () => gen !== enrichGeneration,
  });
}

function playFirst(shuffle = false): void {
  const pl = header.value?.playlistId;
  if (!shuffle && firstPlayableTrack.value) {
    void player.play(firstPlayableTrack.value, pl);
  } else if (pl) {
    void player.playList(pl, { shuffle });
  }
}

function maybeAutoplay(): void {
  if (!autoplay.value || didAutoplay || !canPlay.value) return;
  didAutoplay = true;
  playFirst();
}

async function load(): Promise<void> {
  loading.value = true;
  error.value = null;
  try {
    page.value = await browse(browseId.value, params.value, {
      onUpdate: (fresh) => {
        page.value = fresh;
        maybeAutoplay();
        hydrateTrackYears(page.value);
      },
    });
    maybeAutoplay();
    hydrateTrackYears(page.value);
  } catch (err) {
    error.value = String(err);
  } finally {
    loading.value = false;
  }
}

const { sentinel, loadingMore } = useInfiniteScroll(
  async () => {
    const current = page.value!;
    const more = await browseMore(current.continuation!);
    if (trackShelf.value) trackShelf.value.items.push(...more.items);
    current.shelves.push(...more.shelves);
    current.continuation = more.continuation;
    hydrateTrackYears(page.value);
  },
  () => Boolean(page.value?.continuation),
);

onMounted(load);
onBeforeUnmount(() => {
  enrichGeneration++;
});
</script>

<template>
  <div v-if="loading" class="flex animate-pulse flex-col gap-8" aria-label="Loading">
    <div class="flex items-end gap-6">
      <div class="size-52 rounded-3xl bg-white/10" />
      <div class="flex-1 space-y-3">
        <div class="h-8 w-1/2 rounded bg-white/10" />
        <div class="h-4 w-1/3 rounded bg-white/5" />
      </div>
    </div>
    <div v-for="n in 6" :key="n" class="h-12 rounded-xl bg-white/[0.05]" />
  </div>

  <EmptyState v-else-if="error" mood="sleepy" title="Couldn't load this page" :message="error">
      <button class="glass glass-hover rounded-xl px-4 py-2 text-sm" @click="load">Try again</button>
    </EmptyState>

  <div v-else-if="page" class="flex flex-col gap-10">
    <!-- Artist: wide hero image. -->
    <header
      v-if="header?.kind === 'artist'"
      class="relative -mx-8 -mt-2 flex min-h-72 items-end overflow-hidden px-8 pb-8"
    >
      <img
        v-if="header.thumbnail"
        :src="header.thumbnail"
        alt=""
        class="absolute inset-0 -z-10 size-full object-cover object-[center_25%] opacity-70"
      />
      <div class="absolute inset-0 -z-10 bg-gradient-to-t from-night via-night/40 to-transparent" />
      <div class="max-w-3xl">
        <h1 class="text-6xl font-black tracking-tight drop-shadow-lg">{{ header.title }}</h1>
        <p v-if="header.subtitle || header.secondSubtitle" class="mt-2 flex flex-wrap items-center gap-x-2 text-sm text-ink-soft">
          <span v-if="header.subtitle">{{ header.subtitle }}</span>
          <span v-if="header.subtitle && header.secondSubtitle" aria-hidden="true">•</span>
          <span v-if="header.secondSubtitle" class="text-ink-faint">{{ header.secondSubtitle }}</span>
        </p>
        <div class="mt-5 flex gap-3">
          <button
            v-if="header.playlistId"
            class="inline-flex items-center gap-2 rounded-full bg-accent px-5 py-2.5 text-sm font-semibold shadow-xl shadow-accent/30 transition hover:brightness-110"
            @click="player.playList(header.playlistId)"
          >
            <Shuffle class="size-4" /> Shuffle
          </button>
          <button
            v-if="header.radioPlaylistId"
            class="glass glass-hover inline-flex items-center gap-2 rounded-full px-5 py-2.5 text-sm font-semibold"
            @click="player.playList(header.radioPlaylistId)"
          >
            <Radio class="size-4" /> Radio
          </button>
        </div>
      </div>
    </header>

    <!-- Album or playlist: artwork beside the details. -->
    <header v-else-if="header" class="flex flex-col gap-6 sm:flex-row sm:items-end">
      <button
        type="button"
        class="group relative size-52 shrink-0 overflow-hidden rounded-3xl bg-white/5 shadow-2xl shadow-shade/60 xl:size-60"
        :class="canPlay ? 'cursor-pointer' : 'cursor-default'"
        :aria-label="canPlay ? `Play ${header.title}` : header.title"
        @click="canPlay && playFirst()"
      >
        <img v-if="header.thumbnail" :src="header.thumbnail" alt="" class="size-full object-cover transition duration-500 group-hover:scale-105" />
        <Music v-else class="m-auto size-full p-16 text-ink-faint" />
        <span
          v-if="canPlay"
          class="absolute right-3 bottom-3 grid size-12 translate-y-2 place-items-center rounded-full bg-accent text-ink opacity-0 shadow-xl shadow-shade/50 transition group-hover:translate-y-0 group-hover:opacity-100 hover:scale-105"
        >
          <Play class="size-5 translate-x-px" fill="currentColor" />
        </span>
      </button>
      <div class="min-w-0 flex-1">
        <p class="text-xs font-semibold tracking-widest text-ink-faint uppercase">{{ header.subtitle }}</p>
        <h1 class="mt-2 text-4xl font-black tracking-tight xl:text-5xl">{{ header.title }}</h1>
        <p v-if="header.artists.length" class="mt-2 text-sm font-medium text-ink-soft">
          <ArtistLinks :artists="header.artists" />
        </p>
        <p
          v-if="header.secondSubtitle || header.plays"
          class="mt-1 flex flex-wrap items-center gap-x-1.5 text-xs text-ink-faint"
        >
          <span v-if="header.secondSubtitle">{{ header.secondSubtitle }}</span>
          <span v-if="header.secondSubtitle && header.plays" aria-hidden="true">•</span>
          <span v-if="header.plays" class="tabular-nums" title="Estimated total plays across album tracks">{{ header.plays }}</span>
        </p>
        <p
          v-if="header.description"
          class="mt-3 max-w-2xl cursor-pointer text-sm whitespace-pre-line text-ink-soft select-text"
          :class="!showFullDescription && 'line-clamp-2'"
          :title="showFullDescription ? '' : 'Show more'"
          @click="showFullDescription = !showFullDescription"
        >
          {{ header.description }}
        </p>
        <div v-if="canPlay" class="mt-5 flex gap-3">
          <button
            class="inline-flex items-center gap-2 rounded-full bg-accent px-5 py-2.5 text-sm font-semibold shadow-xl shadow-accent/30 transition hover:brightness-110"
            @click="playFirst()"
          >
            <Play class="size-4" fill="currentColor" /> Play
          </button>
          <button
            v-if="header.playlistId"
            class="glass glass-hover inline-flex items-center gap-2 rounded-full px-5 py-2.5 text-sm font-semibold"
            @click="playFirst(true)"
          >
            <Shuffle class="size-4" /> Shuffle
          </button>
        </div>
      </div>
    </header>

    <TrackList
      v-if="trackShelf"
      :items="trackShelf.items"
      :context="header?.playlistId"
      :playlist-browse-id="header?.kind === 'playlist' ? browseId : undefined"
      :show-index="header?.kind === 'album'"
      :show-album="header?.kind !== 'album'"
      :show-year="showTrackYears"
      @removed="(i) => trackShelf?.items.splice(i, 1)"
    />

    <MediaShelf v-for="(shelf, i) in otherShelves" :key="i" :shelf="shelf" :show-year="showTrackYears" />

    <EmptyState v-if="!page.shelves.length" title="Nothing here yet" />

    <div :ref="sentinel" class="h-px" />
    <p v-if="loadingMore" class="text-center text-sm text-ink-faint">Loading more…</p>
  </div>
</template>
