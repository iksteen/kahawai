<script setup lang="ts">
import { itemProviders } from '../domain/attribution.ts'
import { trackKey } from '../domain/queue.ts'
/// One item's page: a film, a series, or an episode.
///
/// Three failures live here and they are three different things — see
/// `composables/item.ts`. The one that takes the screen is the item itself;
/// the children's failure is a line where the list would be; and anything you
/// asked for that did not work is a line on a page that is otherwise intact.
///
/// An album's page needs the queue that outlives it, so it lands with the
/// queue in phase 12.
import { computed, ref, watch } from 'vue'
import { useQuery } from '@tanstack/vue-query'
import { useRoute, useRouter } from 'vue-router'

import Attribution from '../components/Attribution.vue'
import Btn from '../components/Btn.vue'
import MatchDialog from '../components/MatchDialog.vue'
import MatchButton from '../components/MatchButton.vue'
import CapabilityDebug from '../components/CapabilityDebug.vue'
import SubtitlePanel from '../components/SubtitlePanel.vue'
import DetailHead from '../components/DetailHead.vue'
import Art from '../components/Art.vue'
import CastList from '../components/CastList.vue'
import Failed from '../components/Failed.vue'
import Icon from '../components/Icon.vue'
import { childCount, continueAt, discsIn, ordered, seasonsIn } from '../domain/detail.ts'
import {
  deliveryPlan,
  groupSources,
  planRow,
  size,
  sourceLocation,
  subtitleChip,
  subtitleChipTitle,
} from '../domain/source.ts'
import {
  episodeOf,
  hms,
  projecting,
  resumeMs,
  seasonLabel,
  seasonOf,
  seLabel,
  watchedPct,
} from '../domain/label.ts'
import { chapterTitle } from '../domain/chapters.ts'
import { adminItemLog } from '../api/generated/kahawai.ts'
import { catalogueDetail } from '../api/catalogue.ts'
import { useLibraries } from '../composables/catalogue.ts'
import { notify } from '../composables/notices.ts'
import { loadMask } from '../api/capabilities.ts'
import { maskSummary } from '../domain/capability-mask.ts'
import { SUBTITLE_MODE } from '../domain/prefs.ts'
import { sentence } from '../domain/refusal.ts'
import { saveAs } from '../api/download.ts'
import { itemName } from '../domain/titles.ts'
import { seasonSegment } from '../domain/routes.ts'
import { useScreenName } from '../composables/title.ts'
import { whoAmI } from '../api/session.ts'
import { playbackItemQuery, useChildren, useItem, useWatched } from '../composables/item.ts'
import { backTo } from '../composables/scroll.ts'
import { usePrefs } from '../composables/prefs.ts'
import { useQueue } from '../composables/queue.ts'

const route = useRoute()
const router = useRouter()

const id = computed(() => String(route.params.id ?? ''))
const library = computed(() => String(route.params.library ?? ''))

const matching = ref<string | null>(null)
async function matched(ids: string[]) {
  if (ids[0] && ids[0] !== id.value)
    await router.replace({ name: 'detail', params: { library: library.value, id: ids[0] } })
  else
    await Promise.all([
      refreshItem(),
      ...(item.value?.kind === 'series' || item.value?.kind === 'album'
        ? [children.refetch()]
        : []),
    ])
}
// These inputs choose both the automatic playback source and the default
// subtitle target. Do not expose a provisional source before they arrive.
const prefs = usePrefs()
const libraries = useLibraries()
const mediaType = computed(
  () => libraries.data.value?.find((l) => l.id === library.value)?.media_type ?? '',
)
const playbackPrefs = computed(() => prefs.query.data.value?.prefs ?? [])
const playbackReady = computed(() => !prefs.query.isPending.value && !libraries.isPending.value)
const query = useItem(id, { prefs: playbackPrefs, mediaType, ready: playbackReady }, library)
// A source choice belongs to this visit, never to the user's preferences.
const sourceOverride = ref<number>()
const subtitleSourceOverride = ref<number>()
watch(
  [id, library],
  () => {
    sourceOverride.value = undefined
    subtitleSourceOverride.value = undefined
  },
  { flush: 'sync' },
)
const sourceQuery = useQuery(
  computed(() => ({
    ...playbackItemQuery(
      id.value,
      library.value,
      playbackPrefs.value,
      mediaType.value,
      sourceOverride.value,
      query.data.value?.sources.find((s) => s.source_id === sourceOverride.value)?.media_entry_id,
    ),
    enabled: sourceOverride.value !== undefined && playbackReady.value,
  })),
)
// Keep the item and source choices on screen if checking an override fails.
const item = computed(() =>
  sourceOverride.value === undefined
    ? query.data.value
    : (sourceQuery.data.value ?? query.data.value),
)
// Only episodes missing their own background need their series metadata.
// This is a descriptive GET, without playback negotiation. Query keys include
// the library so navigation cannot borrow artwork from a previous library.
const backgroundParent = computed(() =>
  item.value?.kind === 'episode' && !item.value.metadata?.backdrop && !item.value.metadata?.banner
    ? (item.value.parent_id ?? '')
    : '',
)
const seriesBackground = useQuery({
  queryKey: computed(() => ['backdrop', library.value, backgroundParent.value]),
  enabled: computed(() => !!library.value && !!backgroundParent.value),
  queryFn: () => catalogueDetail(library.value, backgroundParent.value),
})
const backgroundItem = computed(() =>
  backgroundParent.value && seriesBackground.data.value?.id === backgroundParent.value
    ? seriesBackground.data.value
    : undefined,
)
const sourceFailure = computed(() =>
  sourceOverride.value === undefined
    ? ''
    : sourceQuery.isError.value
      ? sentence(sourceQuery.error.value)
      : (sourceQuery.data.value?.unavailable?.message ?? ''),
)
const sourceReady = computed(
  () =>
    sourceOverride.value === undefined ||
    (sourceQuery.data.value?.negotiated?.source?.source_id === sourceOverride.value &&
      !sourceFailure.value),
)
async function refreshItem() {
  await Promise.all([
    query.refetch(),
    ...(sourceOverride.value === undefined ? [] : [sourceQuery.refetch()]),
  ])
}
/// UI-17: this screen is titled by the thing on it, and nothing above it knows
/// what that is until the query lands. When it does not land, the failure panel
/// IS the screen — left waiting for a name that is never coming, the tab strip
/// keeps the bare site name and the announcement never happens at all.
useScreenName(
  computed(() => {
    if (item.value) return itemName(item.value)
    return query.isError.value ? 'Could not load this item' : null
  }),
)
const children = useChildren(item)
const { mark, busy } = useWatched(library)

/// HUB-31: the projection is a preference, and it is not read yet — phase 10
/// brings Settings and with it `anime_view`. Until then the projected view is
/// the default, which is what the old client defaults to.
const projected = computed(() => projecting('seasons', children.data.value ?? []))
const episodes = computed(() => ordered(children.data.value ?? [], projected.value))
const seasons = computed(() =>
  children.groups.value.length
    ? children.groups.value
        .filter((group) => group.kind === 'episode')
        .map((group) => group.number ?? null)
    : seasonsIn(episodes.value, projected.value),
)
const seasonTotal = (season: number | null) =>
  children.groups.value.find(
    (group) => group.kind === 'episode' && (group.number ?? null) === season,
  )?.total ?? episodes.value.filter((e) => seasonOf(e, projected.value) === season).length
const seasonWatched = (season: number | null) =>
  children.groups.value.find(
    (group) => group.kind === 'episode' && (group.number ?? null) === season,
  )?.played ??
  episodes.value.filter((e) => seasonOf(e, projected.value) === season && e.played).length
const seasonSeen = (season: number | null) =>
  seasonTotal(season) > 0 && seasonWatched(season) === seasonTotal(season)
const next = computed(() => continueAt(children.data.value ?? null))

/// Hierarchical: an episode goes up to its series, everything else to the
/// library the URL came from — the one that was navigated from, which is the
/// only thing that knows, because a collection can be in more than one.
const up = computed(() => {
  const kind = item.value?.kind
  if ((kind === 'episode' || kind === 'song') && item.value?.parent_id) {
    return {
      label: `← ${item.value.show_title ?? item.value.parent_title ?? (kind === 'song' ? 'Album' : 'Series')}`,
      id: item.value.parent_id,
    }
  }
  if (kind === 'album' && typeof route.params.artist === 'string') {
    return { label: `← ${item.value?.artist ?? 'Artist'}`, id: null, artist: route.params.artist }
  }
  return { label: '← Library', id: null }
})
function goUp() {
  if ('artist' in up.value && up.value.artist) {
    backTo(router, {
      name: 'artist',
      params: { library: library.value, artist: up.value.artist },
    })
    return
  }
  if (up.value.id) {
    backTo(router, { name: 'detail', params: { library: library.value, id: up.value.id } })
  } else {
    backTo(router, { name: 'library', params: { library: library.value } })
  }
}

const works = computed(() => groupSources(item.value?.sources ?? []))
const automaticSource = computed(
  () => query.data.value?.negotiated?.source?.source_id ?? works.value[0]?.id,
)
const selectedSource = computed(() => sourceOverride.value ?? automaticSource.value)
const selectedWork = computed(() => works.value.find((work) => work.id === selectedSource.value))
const best = computed(() => selectedWork.value?.parts[0])
// Subtitle lookup uses persisted hashes/metadata, even when playback cannot
// negotiate an offline source. Its override does not change what Play starts.
const subtitleSource = computed(() => subtitleSourceOverride.value ?? selectedSource.value)
const subtitleNeedsQuery = computed(
  () =>
    subtitleSourceOverride.value !== undefined &&
    subtitleSource.value !== item.value?.negotiated?.source?.source_id,
)
const subtitleQuery = useQuery(
  computed(() => ({
    ...playbackItemQuery(
      id.value,
      library.value,
      playbackPrefs.value,
      mediaType.value,
      subtitleSource.value,
      query.data.value?.sources.find((s) => s.source_id === subtitleSource.value)?.media_entry_id,
    ),
    enabled: subtitleNeedsQuery.value && playbackReady.value,
  })),
)
const subtitleDetail = computed(() =>
  subtitleNeedsQuery.value ? subtitleQuery.data.value : item.value,
)
const subtitleListingKnown = computed(
  () =>
    subtitleSource.value !== undefined &&
    subtitleDetail.value?.negotiated?.source?.source_id === subtitleSource.value,
)
const subtitleWork = computed(() => works.value.find((work) => work.id === subtitleSource.value))
const canPlay = computed(
  () =>
    sourceReady.value &&
    selectedWork.value?.whole &&
    selectedWork.value.parts.every((part) => part.available),
)
function sourceLabel(work: (typeof works.value)[number]) {
  const first = work.parts[0]!
  const video = first.streams?.video?.[0]
  return [
    sourceLocation(first),
    work.parts.map((part) => part.path_rel.split('/').at(-1)).join(' + '),
    video ? [video.height ? `${video.height}p` : '', video.codec].filter(Boolean).join(' ') : '',
    size(work.parts.reduce((total, part) => total + part.size, 0)),
    !work.whole ? 'incomplete' : work.parts.some((part) => !part.available) ? 'offline' : '',
  ]
    .filter(Boolean)
    .join(' · ')
}
const automaticLabel = computed(() => {
  const work = works.value.find((work) => work.id === automaticSource.value)
  return work ? `Automatic · ${sourceLabel(work)}` : 'Automatic'
})

/// HUB-24: the media type's wishlist and this title's own subtitle choice.
const subLanguages = computed(() =>
  (prefs.known.value[`subs.${mediaType.value}`] ?? '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean),
)
const titleScope = computed(() => item.value?.parent_id ?? item.value?.id ?? '')
const titleChoice = computed(() => {
  const chosen = (key: string) =>
    prefs.query.data.value?.prefs.find((p) => p.scope === titleScope.value && p.key === key)?.value
  const subs = chosen('subs') ?? ''
  return subs === 'off' && chosen(SUBTITLE_MODE) === 'none' ? 'none' : subs
})
/// The file's own frame rate, for the drift warning on a candidate.
const fileFps = computed(() => {
  const fps = subtitleWork.value?.parts[0]?.streams?.video?.[0]?.fps
  return fps ? fps[0] / fps[1] : null
})

/// A download, a removal or a cleared override all change what this page shows.
async function subtitlesChanged() {
  await Promise.all([
    refreshItem(),
    prefs.query.refetch(),
    ...(subtitleNeedsQuery.value ? [subtitleQuery.refetch()] : []),
  ])
}

/// What the stored capability mask changes, if anything.
/// The mask this page's verdict was computed against. Re-read rather than
/// captured, because the panel below can change it — and a badge that still
/// reports the mask it USED to be is worse than no badge.
const mask = ref(loadMask())
const masked = computed(() => maskSummary(mask.value))
const showCaps = ref(false)

/// Re-ASK, do not just re-badge. The negotiated half of this page is an answer
/// to the capability profile, so editing the mask invalidates it: the delivery,
/// the ASS rung and the reasons all move.
async function maskChanged() {
  mask.value = loadMask()
  await refreshItem()
}

/// OPS-10: the LAST session for this item, whoever played it.
///
/// The point is debugging a report from somebody else, after they have closed
/// the player — so it is on the item, not on the session, and it is here
/// rather than in the admin panel because this is the page you are on when
/// somebody says "this one would not play".
const me = whoAmI()

/// A record's actions are the queue's. `playAlbum` replaces what is playing and
/// `appendAlbum` does not — both are what somebody asked for, and neither is
/// the other.
const queue = useQueue()
const tracks = computed(() => children.data.value ?? [])
const discs = computed(() => discsIn(tracks.value))
const isMultiDisc = computed(() => discs.value.length > 1)
/// Which track of THIS record is playing, so the list can mark it. By id: the
/// queue may hold another record entirely.
const nowPlaying = computed(() =>
  queue.playing.value ? trackKey(queue.playing.value.track) : null,
)

/// Why the two actions cannot be pressed, or '' when they can. Said out loud
/// as well as in a title: a disabled button is out of the tab order, so its
/// tooltip is unreachable by exactly the people who need the sentence.
const whyNoTracks = computed(() => {
  if (tracks.value.length) return ''
  if (children.isError.value) return 'The track list could not be read.'
  if (children.isPending.value) return 'Still reading the track list…'
  return 'This record has no tracks.'
})
async function itemLog() {
  try {
    saveAs(`item-${id.value}.log`, await adminItemLog(id.value))
  } catch (cause) {
    notify(`Could not download the session log: ${sentence(cause)}`)
  }
}

/// A re-ask that failed under a page that is still standing. Not the screen:
/// what is on it is a moment out of date, not wrong.
watch(
  () => query.isError.value && item.value !== undefined,
  (stale) => stale && notify(`Could not re-read this item: ${sentence(query.error.value)}`),
)
const resumeAt = computed(() => (item.value ? resumeMs(item.value) : 0))

const subline = computed(() => {
  const it = item.value
  if (!it) return ''
  if (it.kind === 'series')
    return childCount(children.data.value ?? null, 'episode', 'episodes', children.total.value)
  if (it.kind === 'album') {
    return [
      it.artist,
      childCount(children.data.value ?? null, 'track', 'tracks', children.total.value),
    ]
      .filter(Boolean)
      .join(' · ')
  }
  return [
    it.kind === 'episode' && it.show_title ? it.show_title : '',
    it.kind === 'episode' ? seLabel(it.season, it.episode, it.episode_end) : '',
    it.metadata?.genres?.length ? it.metadata.genres.join(' · ') : '',
  ]
    .filter(Boolean)
    .join(' · ')
})

/// `at` is a position in milliseconds; leaving it out resumes. Zero is
/// "play from start", which is the same statement — the player reads a
/// number, so a chapter is one too rather than a second kind of link.
function play(at?: number, chapter = false) {
  if (!canPlay.value) return
  const source = chapter ? selectedSource.value : sourceOverride.value
  void router.push({
    name: 'player',
    params: { library: library.value, id: id.value },
    query: {
      ...(at === undefined ? {} : { start: String(Math.round(at)) }),
      ...(source === undefined
        ? {}
        : {
            source:
              item.value?.sources.find((s) => s.source_id === source)?.media_entry_id ??
              String(source),
          }),
      ...(chapter ? { chapter: '1' } : {}),
    },
  })
}

function openSeason(season: number | null) {
  void router.push({
    name: 'season',
    params: { library: library.value, id: id.value, season: seasonSegment(season) },
  })
}

function openItem(child: string) {
  void router.push({ name: 'detail', params: { library: library.value, id: child } })
}

/// One press for a season somebody has already watched elsewhere — the
/// alternative is thirteen presses. WHICH episodes are in it is decided here,
/// because the season a viewer sees can be a projection of absolute numbering
/// and the hub would have to guess.
function markSeason(season: number | null, played: boolean) {
  const inSeason = episodes.value.filter((e) => seasonOf(e, projected.value) === season)
  void mark(
    item.value!.id,
    played,
    inSeason.map((e) => e.id),
    children.groups.value.length ? season : undefined,
  )
}
</script>

<template>
  <!-- There is no page without the item, so this one takes the screen — and it
       offers somewhere to go, because a page you can only leave by editing the
       URL is a dead end. -->
  <!-- Only when there is nothing to show. A background re-ask can fail while
       the page is perfectly good — a tick invalidates this query, so a blip
       there would have replaced a page the viewer was reading, over a write
       that had landed. -->
  <Failed
    v-if="query.isError.value && !item"
    what="Could not load this item."
    :message="sentence(query.error.value)"
    away="Back to library"
    @retry="query.refetch()"
    @away="backTo(router, { name: 'library', params: { library } })"
  />

  <main v-else-if="item">
    <!-- No margin of its own: the gap under it belongs to the head below,
         which carries `.detail-head`'s 22px. This button is the one back
         button in the app that is not `.back`. -->
    <Btn ghost small @click="goUp">{{ up.label }}</Btn>

    <DetailHead
      :item="item"
      :subline="subline"
      :background-item="backgroundItem"
      :progress="item.kind === 'series' ? null : undefined"
    >
      <template v-if="item.kind === 'series'">
        <!-- The series' one action: get on with it. Named, so it is obvious
             which episode pressing it starts — and numbered the way the list
             below is, because reading the native fields here put "Continue ·
             E10" above a row reading "S01E10". -->
        <template v-if="next">
          <Btn @click="openItem(next.id)">
            ▶ Continue ·
            {{ seLabel(seasonOf(next, projected), episodeOf(next, projected), next.episode_end) }}
          </Btn>
          <span class="text-[13px] text-dim">{{ next.title }}</span>
        </template>
      </template>

      <!-- A record's two actions. Both are queue operations, and they are
           different questions: Play replaces what is playing, Add does not
           disturb it. Neither is offered while the track list is still coming,
           because both of them ARE the track list. -->
      <template v-else-if="item.kind === 'album'">
        <!-- A disabled control must SAY why. Absent data and an empty record
             are different reasons, and neither of them is "no". -->
        <Btn :disabled="!!whyNoTracks" :title="whyNoTracks" @click="queue.playAlbum(tracks)">
          ▶ Play
        </Btn>
        <Btn
          ghost
          :disabled="!!whyNoTracks"
          :title="whyNoTracks"
          @click="queue.appendAlbum(tracks)"
        >
          Add to queue
        </Btn>
        <span v-if="whyNoTracks" class="text-dim">{{ whyNoTracks }}</span>
      </template>

      <template v-else>
        <div v-if="works.length > 1" class="basis-full">
          <label for="playback-source" class="mb-1 block text-[13px] text-dim">Source</label>
          <select
            id="playback-source"
            v-model="sourceOverride"
            class="w-full max-w-[42rem] truncate rounded-md border border-line bg-surface px-2 py-2 text-[13px]"
          >
            <option :value="undefined">{{ automaticLabel }}</option>
            <option
              v-for="work in works"
              :key="work.id"
              :value="work.id"
              :disabled="!work.whole || work.parts.some((part) => !part.available)"
            >
              {{ sourceLabel(work) }}
            </option>
          </select>
          <p
            v-if="sourceOverride !== undefined && sourceQuery.isPending.value"
            class="mt-1 text-dim"
            role="status"
          >
            Checking this source…
          </p>
          <div v-if="sourceFailure" class="mt-1">
            <p class="text-warn" role="alert">Could not check this source: {{ sourceFailure }}</p>
            <Btn ghost small @click="sourceQuery.refetch()">Try again</Btn>
          </div>
        </div>
        <Btn
          :disabled="!canPlay"
          :title="best?.available ? undefined : 'The machine holding this file is not answering'"
          @click="play()"
        >
          ▶ {{ resumeAt ? 'Resume' : 'Play' }}
        </Btn>
        <Btn v-if="resumeAt > 0" ghost :disabled="!canPlay" @click="play(0)">Play from start</Btn>
        <Btn
          ghost
          small
          :on="item.played"
          :disabled="busy.has(item.id)"
          :title="item.played ? 'Mark as unwatched' : 'Mark as watched without playing it'"
          @click="mark(item.id, !item.played)"
        >
          <Icon name="check" />
          {{ item.played ? 'Watched' : 'Mark watched' }}
        </Btn>
      </template>
    </DetailHead>

    <CastList
      v-if="item.kind !== 'album' && item.kind !== 'song' && item.metadata?.cast?.length"
      :cast="item.metadata.cast"
      :item="item.id"
      :library="item.library_id"
    />

    <!-- A series -->
    <template v-if="item.kind === 'series'">
      <!-- Always in the document, and empty most of the time: a live region
           inserted together with its text is not reliably announced, which is
           the case they are least good at. The button is OUTSIDE it, or its
           label is read as part of the message every time the message changes.
           Everything else this page has to say goes through the shell's notice
           host, which is one permanent region for the whole app. -->
      <div class="flex items-center gap-3 empty:hidden">
        <p class="m-0 text-warn" role="alert">
          {{
            children.isError.value
              ? `Could not load the episodes: ${sentence(children.error.value)}`
              : ''
          }}
        </p>
        <Btn v-if="children.isError.value" ghost small @click="children.refetch()">Try again</Btn>
      </div>
      <p v-if="!children.isError.value && children.data.value?.length === 0" class="text-dim">
        No episodes in this series yet.
      </p>

      <section v-for="season in seasons" :key="String(season)" class="mt-6">
        <div class="mb-3 flex flex-wrap items-center gap-3">
          <button
            class="w-14 shrink-0 cursor-pointer rounded focus-visible:outline-teal"
            type="button"
            :aria-label="`Open ${seasonLabel(season, projected)}`"
            @click="openSeason(season)"
          >
            <Art :item="item" size="thumb" :season="season" :progress="false" />
          </button>
          <!-- The heading is the way into the season's own page, where the
               episodes are stills rather than rows. -->
          <h2 class="m-0">
            <button
              class="flex cursor-pointer items-baseline gap-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase hover:text-teal"
              type="button"
              @click="openSeason(season)"
            >
              {{ seasonLabel(season, projected) }}
              <span class="text-dimmer" aria-hidden="true">→</span>
            </button>
          </h2>
          <span class="font-mono text-[12px] text-dimmer">
            {{ seasonWatched(season) }}/{{ seasonTotal(season) }}
            watched
          </span>
          <button
            class="cursor-pointer text-[12px] text-dim underline hover:text-text"
            type="button"
            @click="markSeason(season, !seasonSeen(season))"
          >
            {{ seasonSeen(season) ? 'Mark season unwatched' : 'Mark season watched' }}
          </button>
        </div>

        <ul class="flex flex-col">
          <li
            v-for="episode in episodes.filter((e) => seasonOf(e, projected) === season)"
            :key="episode.id"
            class="flex items-center gap-2 border-b border-hairline last:border-0"
          >
            <button
              class="flex min-w-0 flex-1 cursor-pointer items-center gap-3 py-2 text-left hover:text-teal"
              type="button"
              @click="openItem(episode.id)"
            >
              <span class="w-20 shrink-0 sm:w-28" style="--card-ratio: 16 / 9">
                <Art :item="episode" size="card1x" />
              </span>
              <span class="min-w-0 flex-1">
                <span class="mb-1 flex flex-wrap items-center gap-2 font-mono text-[12px] text-dim">
                  {{
                    seLabel(
                      seasonOf(episode, projected),
                      episodeOf(episode, projected),
                      episode.episode_end,
                    )
                  }}
                  <!-- Keep the file's number alongside its projected number. -->
                  <span v-if="projected" class="text-dimmer">#{{ episode.episode }}</span>
                  <span v-if="episode.id === next?.id && !episode.played" class="chip-sand">
                    next up
                  </span>
                </span>
                <span class="block truncate">{{ episode.title }}</span>
              </span>
              <span class="hidden w-16 shrink-0 text-right font-mono text-[12px] text-dim sm:block">
                {{
                  !episode.played && episode.resume_position_ms && episode.resume_duration_ms
                    ? `${Math.round(watchedPct(episode) ?? 0)}% in`
                    : ''
                }}
              </span>
            </button>
            <!-- A sibling of the row's own button rather than inside it: a
                 button within a button is invalid, and a click that both
                 ticked the episode and opened it would be neither. -->
            <button
              class="shrink-0 cursor-pointer p-2"
              :class="episode.played ? 'text-teal' : 'text-dimmer hover:text-dim'"
              :disabled="busy.has(episode.id)"
              :title="episode.played ? 'Mark as unwatched' : 'Mark as watched'"
              :aria-label="`${episode.played ? 'Mark as unwatched' : 'Mark as watched'}: ${episode.title}`"
              type="button"
              @click="mark(episode.id, !episode.played)"
            >
              <Icon name="check" :size="15" />
            </button>
          </li>
        </ul>
      </section>
      <Btn
        v-if="children.hasNextPage.value"
        ghost
        small
        class="mt-3"
        :disabled="children.isFetchingNextPage.value"
        @click="children.fetchNextPage()"
      >
        {{ children.isFetchingNextPage.value ? 'Loading…' : 'Load more episodes' }}
      </Btn>
    </template>

    <!-- A record's track list. Pressing a track plays the RECORD from there,
         rather than that track alone: the numbered list is the record, and
         somebody pressing track 4 of nine means "start here". Adding one track
         on its own is the other button, and it levels by its own gain. -->
    <template v-else-if="item.kind === 'album'">
      <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">Tracks</h2>
      <div class="flex items-center gap-3 empty:hidden">
        <p class="m-0 text-warn" role="alert">
          {{
            children.isError.value
              ? `Could not load the track list: ${sentence(children.error.value)}`
              : ''
          }}
        </p>
        <Btn v-if="children.isError.value" ghost small @click="children.refetch()">Try again</Btn>
      </div>
      <p v-if="!children.isError.value && children.data.value?.length === 0" class="text-dim">
        No tracks in this record.
      </p>
      <div v-else class="flex flex-col gap-5">
        <section v-for="disc in discs" :key="disc.number">
          <!-- Whole-record controls remain in the header. Per-disc controls
               appear only when they describe a real choice. -->
          <div v-if="isMultiDisc" class="mb-1 flex flex-wrap items-center gap-2">
            <h3 class="mr-auto text-[13px] font-[650] tracking-[0.06em] text-dim uppercase">
              Disc {{ disc.number }}
            </h3>
            <Btn
              ghost
              small
              :disabled="!!whyNoTracks"
              @click="queue.playAlbum(disc.entries.map((entry) => entry.track))"
            >
              ▶ Play disc {{ disc.number }}
            </Btn>
            <Btn
              ghost
              small
              :disabled="!!whyNoTracks"
              @click="queue.appendAlbum(disc.entries.map((entry) => entry.track))"
            >
              Add disc {{ disc.number }} to queue
            </Btn>
          </div>
          <ul class="flex flex-col">
            <li
              v-for="entry in disc.entries"
              :key="trackKey(entry.track)"
              class="flex items-center gap-3 border-b border-hairline last:border-0"
              :class="trackKey(entry.track) === nowPlaying && 'text-teal'"
            >
              <button
                class="flex flex-1 cursor-pointer items-center gap-3 py-1.5 text-left hover:text-teal"
                type="button"
                :aria-current="trackKey(entry.track) === nowPlaying ? 'true' : undefined"
                :title="whyNoTracks || `Play this record from ${entry.track.title}`"
                :disabled="!!whyNoTracks"
                @click="queue.playAlbum(tracks, entry.albumIndex)"
              >
                <!-- The playing row is marked rather than numbered: which one
                     it is matters more than where it sits. -->
                <span class="w-8 shrink-0 text-right font-mono text-[12px] text-dim">
                  {{
                    trackKey(entry.track) === nowPlaying
                      ? '▶'
                      : (entry.track.episode ?? entry.albumIndex + 1)
                  }}
                </span>
                <span class="flex-1 truncate">{{ entry.track.title }}</span>
              </button>
              <span v-if="entry.track.played" class="flex text-teal" title="played">
                <Icon name="check" :size="13" />
              </span>
              <button
                class="cursor-pointer px-2 py-1.5 font-mono text-[11px] text-dim hover:text-teal"
                type="button"
                :disabled="!!whyNoTracks"
                :aria-label="`Add ${entry.track.title} to the queue`"
                title="Add to the queue"
                @click="queue.appendTrack(entry.track)"
              >
                +
              </button>
            </li>
          </ul>
        </section>
      </div>
      <Btn
        v-if="children.hasNextPage.value"
        ghost
        small
        class="mt-3"
        :disabled="children.isFetchingNextPage.value"
        @click="children.fetchNextPage()"
      >
        {{ children.isFetchingNextPage.value ? 'Loading…' : 'Load more tracks' }}
      </Btn>
    </template>

    <!-- A film or an episode -->
    <template v-else>
      <!-- What the hub says it would do with this file, for this client. Never
           re-derived here: the point of asking the item what it would serve is
           that the answer comes from the code that will serve it. -->
      <section v-if="sourceReady && item.negotiated" class="mt-8">
        <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">
          Playback plan
        </h2>
        <div class="rounded-md border border-line bg-surface p-3">
          <div class="mb-2 flex items-center gap-3">
            <span
              class="rounded px-2 py-0.5 font-mono text-[12px] font-[650]"
              :class="`chip-${deliveryPlan(item.negotiated.cost).tone}`"
            >
              {{ deliveryPlan(item.negotiated.cost).chip }}
            </span>
            <span v-if="deliveryPlan(item.negotiated.cost).note" class="text-[13px] text-dim">
              {{ deliveryPlan(item.negotiated.cost).note }}
            </span>
            <!-- A mask left on can never be mistaken for a bug, which is the
                 whole trap this affordance would otherwise set. The panel that
                 SETS one comes with the player; the profile above already
                 reads it, so the badge cannot wait for that. -->
            <span
              v-if="masked.length"
              class="ml-auto rounded bg-warn/15 px-2 py-0.5 font-mono text-[11px] text-warn"
              title="A mask is active — this is not what your real browser would get"
            >
              masked
            </span>
          </div>
          <!-- One row per elementary stream, because that is the grain
               negotiation decides at: a file can copy its video and re-encode
               only its audio. Block-level siblings, not flex items of the
               button row below: wrapped in it they sat inline BETWEEN the two
               buttons and wrapped around them. -->
          <div
            v-for="row in [
              { label: 'video', verdict: item.negotiated.streams.video },
              { label: 'audio', verdict: item.negotiated.streams.audio },
            ]"
            :key="row.label"
            class="grid grid-cols-[80px_1fr] gap-2 font-mono text-[12px]"
          >
            <span class="text-dim">{{ row.label }}</span>
            <span v-if="row.verdict">
              <span :class="`text-${planRow(row.verdict).tone}`">
                {{ planRow(row.verdict).action }}
              </span>
              <span v-if="planRow(row.verdict).why" class="text-dim">
                — {{ planRow(row.verdict).why }}
              </span>
            </span>
          </div>
          <!-- Here, not in Settings and not only in the player: a mask takes
               effect on the NEXT session, so it has to be settable before Play
               is pressed. -->
          <div class="mt-2 flex flex-wrap items-center gap-2 border-t border-hairline pt-2">
            <Btn ghost small mono :aria-pressed="showCaps" @click="showCaps = !showCaps">
              client capabilities
            </Btn>
            <!-- OPS-10, and only for an admin: what the hub recorded about the
                 last session for this item, whoever played it. -->
            <Btn v-if="me.admin" ghost small @click="itemLog">Last session log</Btn>
          </div>
          <CapabilityDebug v-if="showCaps" class="mt-2" @change="maskChanged" />
        </div>
      </section>

      <!-- The file's own chapters. Buttons, not a table of numbers:
           the useful thing about a chapter is that you can be in it a second
           later, and a viewer who wants "the bit after the recap" should not
           have to start at the beginning and scrub. -->
      <section v-if="sourceReady && item.chapters?.length" class="mt-8 max-w-[46rem]">
        <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">Chapters</h2>
        <ul class="grid grid-cols-[repeat(auto-fill,minmax(15rem,1fr))] gap-x-6">
          <li
            v-for="(chapter, at) in item.chapters"
            :key="`${chapter.start_ms}-${at}`"
            class="border-b border-hairline last:border-0"
          >
            <button
              class="flex w-full cursor-pointer items-baseline gap-3 border-0 bg-transparent px-0 py-1.5 text-left text-text hover:text-teal disabled:cursor-default disabled:text-dim"
              type="button"
              :disabled="!canPlay"
              :title="
                best?.available ? undefined : 'The machine holding this file is not answering'
              "
              @click="play(chapter.start_ms, true)"
            >
              <span class="font-mono text-[12px] text-dim tabular-nums">
                {{ hms(chapter.start_ms) }}
              </span>
              <span>{{ chapterTitle(chapter, at) }}</span>
            </button>
          </li>
        </ul>
      </section>

      <!-- UI-27: grouped into works, so a film in seven numbered parts does
           not read as seven alternative encodes. -->
      <section v-if="works.length" class="mt-8">
        <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">
          {{ works.length === 1 ? 'Source' : 'Sources' }}
        </h2>
        <ul class="flex flex-col gap-2">
          <li
            v-for="work in works"
            :key="work.id"
            class="rounded-md border bg-surface p-2"
            :class="work.id === selectedSource ? 'border-teal' : 'border-line'"
          >
            <div class="flex items-start gap-3">
              <div class="min-w-0 flex-1">
                <div class="mb-1 font-mono text-[11px] text-dim">
                  {{ sourceLocation(work.parts[0]!) }}
                  <template v-if="work.parts.length > 1"> · {{ work.parts.length }} parts</template>
                  <span v-if="!work.whole" class="text-warn">
                    — incomplete, {{ work.parts[0]!.parts }} expected
                  </span>
                </div>
                <div
                  v-for="source in work.parts"
                  :key="`${source.source_id}-${source.part}`"
                  class="truncate font-mono text-[12px] text-dim"
                >
                  {{ source.path_rel }}
                </div>
              </div>
              <MatchButton
                v-if="me.admin"
                always-visible
                :confidence="
                  item.copies.find((copy) => copy.id === work.parts[0]!.collection_item_id)
                    ?.match_confidence
                "
                :label="`${work.parts.map((part) => part.path_rel).join(' + ')} (${sourceLocation(work.parts[0]!)})`"
                title="Search metadata for this source"
                @click="matching = work.parts[0]!.collection_item_id"
              />
            </div>
            <div class="mt-1 flex flex-wrap gap-1.5">
              <span v-if="work.parts[0]!.streams?.container" class="chip">
                {{ work.parts[0]!.streams!.container }}
              </span>
              <span
                v-for="(video, at) in work.parts[0]!.streams?.video ?? []"
                :key="`v${at}`"
                class="chip"
              >
                {{ video.codec }} {{ video.height ? `${video.height}p` : '' }}
              </span>
              <span
                v-for="(audio, at) in work.parts[0]!.streams?.audio ?? []"
                :key="`a${at}`"
                class="chip"
              >
                {{ audio.codec }}{{ audio.language ? ` ${audio.language}` : '' }}
              </span>
              <!-- One chip for the subtitles, not one per track: a file with 26
                   embedded tracks produced 26 chips all reading "text". -->
              <span
                v-if="work.parts[0]!.streams?.subtitles?.length"
                class="chip text-dim"
                :title="subtitleChipTitle(work.parts[0]!.streams!.subtitles!)"
              >
                {{ subtitleChip(work.parts[0]!.streams!.subtitles!) }}
              </span>
              <!-- Summed across the parts: one number for the work. -->
              <span class="chip text-dim">
                {{ size(work.parts.reduce((all, part) => all + part.size, 0)) }}
              </span>
              <!-- A corrected release: v2, REPACK, PROPER. Two files of the
                   same work otherwise look like the same file twice. -->
              <span v-if="work.parts[0]!.revision > 1" class="chip text-sand">
                v{{ work.parts[0]!.revision }}
              </span>
              <span v-if="work.parts.some((part) => !part.available)" class="chip text-warn">
                offline
              </span>
            </div>
          </li>
        </ul>
      </section>
      <!-- Everything this item is connected to that the providers named:
           sequels, the film a series follows, the show an episode belongs to.
           A row that is in the library is a way there; one that is not says
           so rather than offering a link to nothing. -->
      <section v-if="item.related?.length" class="mt-8">
        <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">Related</h2>
        <ul class="flex flex-col gap-1">
          <li v-for="link in item.related" :key="`${link.kind}-${link.title}`">
            <span class="chip text-dim">{{ link.kind.replace('_', ' ') }}</span>
            <button
              v-if="link.item_id"
              class="ml-2 cursor-pointer underline hover:text-teal"
              type="button"
              @click="openItem(link.item_id)"
            >
              {{ link.title ?? '?' }}
            </button>
            <span v-else class="ml-2 text-dim">{{ link.title ?? '?' }} (not in library)</span>
          </li>
        </ul>
      </section>
    </template>

    <!-- Subtitle management belongs to playable video titles. Albums and
         tracks are audio-only; showing an online subtitle search below a
         record's track list is an unrelated action, not an empty state. -->
    <template v-if="item.kind !== 'album' && item.kind !== 'song'">
      <div v-if="works.length > 1" class="mt-8">
        <label for="subtitle-source" class="mb-1 block text-[13px] text-dim">Subtitle source</label>
        <select
          id="subtitle-source"
          v-model="subtitleSourceOverride"
          class="w-full max-w-[42rem] truncate rounded-md border border-line bg-surface px-2 py-2 text-[13px]"
        >
          <option :value="undefined">
            {{ selectedWork ? `Playback source · ${sourceLabel(selectedWork)}` : 'Automatic' }}
          </option>
          <option v-for="work in works" :key="work.id" :value="work.id">
            {{ sourceLabel(work) }}
          </option>
        </select>
      </div>
      <SubtitlePanel
        :library-id="library"
        :source="subtitleDetail?.subtitle_source"
        :item="item"
        :subs="subtitleListingKnown ? (subtitleDetail?.negotiated?.subtitles ?? []) : []"
        :listing-known="subtitleListingKnown"
        :languages="subLanguages"
        :title-choice="titleChoice"
        :fps="fileFps"
        @changed="subtitlesChanged"
        @cleared="subtitlesChanged"
      />
    </template>

    <section v-if="!works.length && item.copies?.length" class="mt-8">
      <h2 class="mb-2 text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">Sources</h2>
      <ul class="flex flex-col gap-2">
        <li
          v-for="copy in item.copies"
          :key="copy.id"
          class="flex items-center gap-3 rounded-md border border-line bg-surface p-2"
        >
          <div class="min-w-0 flex-1">
            <div class="font-mono text-[11px] text-dim">{{ sourceLocation(copy) }}</div>
            <div>{{ copy.title }}</div>
            <div
              v-for="path in copy.paths"
              :key="path"
              class="truncate font-mono text-[12px] text-dim"
            >
              {{ path }}
            </div>
          </div>
          <MatchButton
            v-if="me.admin"
            always-visible
            :confidence="copy.match_confidence"
            :label="`${copy.title} (${sourceLocation(copy)})`"
            title="Search metadata for this source"
            @click="matching = copy.id"
          />
        </li>
      </ul>
    </section>
    <MatchDialog
      v-if="matching"
      :item="{ ...item, collection_item_id: matching }"
      @close="matching = null"
      @applied="matched"
    />
    <Attribution :providers="itemProviders([item, ...(children.data.value ?? [])])" />
  </main>
</template>

<style scoped>
@reference '../theme.css';

.chip {
  @apply rounded border border-line px-1.5 py-0.5 font-mono text-[11px];
}
.chip-sand {
  @apply rounded bg-sand/15 px-1.5 py-0.5 font-mono text-[11px] text-sand;
}
.chip-teal {
  @apply bg-teal/15 text-teal;
}
.chip-warn {
  @apply bg-warn/15 text-warn;
}
</style>
