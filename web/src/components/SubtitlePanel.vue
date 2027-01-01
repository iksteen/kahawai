<script setup lang="ts">
/// HUB-24: the subtitles this item has, and finding more.
///
/// The PLAYER is where tracks get picked; this section is about managing
/// downloads, so the file's own tracks are one line of prose and the hub-stored
/// ones are the list.
import { computed, nextTick, onBeforeUnmount, onMounted, ref, useTemplateRef, watch } from 'vue'

import Btn from './Btn.vue'
import type { SubtitleSource } from '../api/generated/model/subtitleSource.ts'
import type { Candidate } from '../api/generated/model/candidate.ts'
import type { Quota } from '../api/generated/model/quota.ts'
import type { TrackListing } from '../api/generated/model/trackListing.ts'
import { notify } from '../composables/notices.ts'
import { putPref } from '../composables/prefs.ts'
import { SUBTITLE_MODE } from '../domain/prefs.ts'
import { quotaLabel } from '../domain/quota.ts'
import { sentence } from '../domain/refusal.ts'
import {
  catalogueSubtitleDelete,
  catalogueSubtitleDownload,
  catalogueSubtitleSearch,
} from '../api/generated/kahawai.ts'

const props = withDefaults(
  defineProps<{
    item: { id: string; title: string; parent_id?: string | null }
    libraryId: string
    source?: SubtitleSource | null | undefined
    subs: TrackListing[]
    listingKnown?: boolean
    /// The media type's subtitle language preference (HUB-33). The search is
    /// filtered by it, with a one-click unfiltered retry.
    languages: string[]
    /// A standing choice for THIS title, which beats the language list in
    /// Settings — so it has to be visible here, and revocable. A language, `off`
    /// for forced lines only, or `none`.
    titleChoice: string
    /// The file's own frame rate, for the drift warning.
    fps?: number | null | undefined
  }>(),
  { listingKnown: true },
)

const emit = defineEmits<{ changed: []; cleared: [] }>()

const busy = ref(false)

const note = ref('')
const quota = ref<Quota | null>(null)
/// `null` while the dialog is closed. An empty array is a search that found
/// nothing, which is a different thing and has its own offer.
const candidates = ref<Candidate[] | null>(null)
type SearchTarget = {
  itemId: string
  libraryId: string
  source?: SubtitleSource | null | undefined
}
let candidateTarget: SearchTarget | null = null
let request = 0

// Cached source choices reuse this panel. Results and in-flight work belong
// to the source that was searched, including after switching away and back.
watch(
  [
    () => props.item.id,
    () => props.libraryId,
    () => props.source?.media_entry_id,
    () => props.source?.source_version,
  ],
  () => {
    request++
    candidateTarget = null
    candidates.value = null
    note.value = ''
    busy.value = false
  },
  { flush: 'sync' },
)

/// The dialog has to be ENTERED to be announced, and Tab must not walk out of
/// it into the page behind: `aria-modal` hides the background from a virtual
/// buffer and does nothing to the tab order. The same shape as `MatchDialog`,
/// which is the other dialog on this page.
const box = useTemplateRef<HTMLElement>('box')
let restore: HTMLElement | null = null

function keys(event: KeyboardEvent) {
  if (!candidates.value) return
  if (event.key === 'Escape') {
    candidates.value = null
    return
  }
  if (event.key !== 'Tab' || !box.value) return
  const stops = [
    ...box.value.querySelectorAll<HTMLElement>('button, input, [tabindex="0"]'),
  ].filter((el) => !el.hasAttribute('disabled'))
  const edge = event.shiftKey ? stops[0] : stops.at(-1)
  if (document.activeElement !== edge) return
  event.preventDefault()
  ;(event.shiftKey ? stops.at(-1) : stops[0])?.focus()
}

watch(candidates, async (open) => {
  if (open) {
    restore = document.activeElement as HTMLElement | null
    await nextTick()
    // The first control in it, found in the DOM: a template ref on a component
    // is its instance, which has no `focus`.
    box.value?.querySelector<HTMLElement>('button, input')?.focus()
  } else {
    restore?.focus()
    restore = null
  }
})

onMounted(() => window.addEventListener('keydown', keys))
onBeforeUnmount(() => {
  request++
  window.removeEventListener('keydown', keys)
})

async function find(languages: string[]) {
  const mine = ++request
  const target = {
    itemId: props.item.id,
    libraryId: props.libraryId,
    source: props.source ? { ...props.source } : null,
  }
  busy.value = true
  note.value = ''
  try {
    if (!target.source) throw new Error('Select an available subtitle source first.')
    const answer = await catalogueSubtitleSearch(target.libraryId, target.itemId, {
      source: target.source,
      languages,
    })
    if (mine !== request) return
    candidateTarget = target
    candidates.value = answer.candidates
    quota.value = answer.quota
    if (answer.candidates.length === 0) {
      note.value = languages.length
        ? `Nothing in ${languages.join(', ')} for this file.`
        : 'No subtitles found for this file.'
    }
  } catch (cause) {
    if (mine !== request) return
    note.value = sentence(cause)
  } finally {
    if (mine === request) busy.value = false
  }
}

async function download(candidate: Candidate) {
  const target = candidateTarget
  if (!target || busy.value) return
  const mine = request
  busy.value = true
  try {
    const answer = await catalogueSubtitleDownload(target.libraryId, target.itemId, {
      source: target.source!,
      file_id: candidate.file_id,
      language: candidate.language,
    })
    if (mine !== request) return
    quota.value = answer.quota
    candidates.value = null
    notify('Subtitle downloaded — it is now a track on this source.')
    emit('changed')
  } catch (cause) {
    if (mine !== request) return
    note.value = sentence(cause)
  } finally {
    if (mine === request) busy.value = false
  }
}

async function remove(track: TrackListing) {
  try {
    if (!props.source) throw new Error('The subtitle source is unavailable.')
    await catalogueSubtitleDelete(props.libraryId, props.item.id, track.id, props.source)
    emit('changed')
  } catch (cause) {
    notify(`Could not remove that track: ${sentence(cause)}`)
  }
}

const TITLE_CHOICES: Record<string, string> = {
  off: 'only forced subtitles',
  none: 'no subtitles',
}

async function followSettings() {
  try {
    const scope = props.item.parent_id ?? props.item.id
    await Promise.all([putPref(scope, 'subs', ''), putPref(scope, SUBTITLE_MODE, '')])
    emit('cleared')
  } catch (cause) {
    notify(`Could not clear the override: ${sentence(cause)}`)
  }
}

/// What is in the FILE, as one line: the player is where these get picked.
const inTheFile = computed(() => {
  if (props.listingKnown === false) return 'Subtitle listing is unavailable for this source.'
  const own = props.subs.filter((s) => s.origin === 'embedded' || s.origin === 'sidecar')
  if (own.length === 0) return 'No subtitles in the file.'
  const languages = [...new Set(own.map((s) => s.language ?? '?'))]
  const shown = languages.slice(0, 12).join(', ')
  const more = languages.length > 12 ? `, +${languages.length - 12} more` : ''
  return `${own.length} in the file: ${shown}${more}`
})

/// What the hub is STORING for this item, which is what can be managed.
const stored = computed(() =>
  props.subs.filter(
    (s) => s.origin === 'downloaded' || s.origin === 'ocr' || s.origin === 'raster',
  ),
)

/// Timed for a different frame rate: the classic cause of progressive drift.
const drifts = (candidate: Candidate) =>
  !!candidate.fps && !!props.fps && Math.abs(candidate.fps - props.fps) > 0.1
</script>

<template>
  <section class="mt-8">
    <div class="mb-2 flex flex-wrap items-center gap-3">
      <h2 class="text-[14px] font-[650] tracking-[0.08em] text-dim uppercase">Subtitles</h2>
      <!-- A standing choice for this title beats the language list in Settings,
           so it has to be visible here — and revocable, or the only way back is
           to guess where it was set. -->
      <span
        v-if="props.titleChoice"
        class="flex items-center gap-1 rounded bg-sand/15 px-1.5 py-0.5 font-mono text-[11px] text-sand"
        title="This title overrides your language settings"
      >
        {{ TITLE_CHOICES[props.titleChoice] ?? props.titleChoice }} for this title
        <button
          class="cursor-pointer px-0.5 hover:text-warn"
          type="button"
          aria-label="Follow my language settings again"
          title="Follow my language settings again"
          @click="followSettings"
        >
          ×
        </button>
      </span>
    </div>

    <p class="text-dim">{{ inTheFile }}</p>

    <ul v-if="stored.length" class="mt-2 flex flex-col">
      <li
        v-for="track in stored"
        :key="track.id"
        class="flex flex-wrap items-center gap-2 border-b border-hairline py-1.5 last:border-0"
      >
        <!-- "ocr" stays visible: machine-read text is imperfect by nature and
             must say so (HUB-32c). -->
        <span class="rounded border border-line px-1.5 py-0.5 font-mono text-[11px] text-dim">
          {{ track.origin }}
        </span>
        <span>{{ track.language ?? '?' }} · {{ track.format }}</span>
        <!-- What this track is DOING for the capabilities this browser
             declares. A stored artefact the ladder currently skips otherwise
             reads as the only subtitle on the item. -->
        <span
          class="rounded border border-line px-1.5 py-0.5 font-mono text-[11px]"
          :class="track.delivery === 'none' ? 'text-dimmer' : 'text-dim'"
          :title="track.note || undefined"
        >
          {{ track.delivery === 'none' ? 'unused' : track.delivery }}
        </span>
        <!-- Only a DOWNLOADED track, and only for whoever spent the provider
             quota on it, or an admin. The caches rebuild themselves, so
             removing one would be a button that undoes nothing. -->
        <Btn v-if="track.deletable" ghost small class="ml-auto" @click="remove(track)">Remove</Btn>
      </li>
    </ul>

    <div class="mt-3 flex flex-wrap items-center gap-2">
      <Btn ghost small :disabled="busy" @click="find(props.languages)">
        {{
          busy
            ? 'Searching…'
            : props.languages.length
              ? `Find subtitles (${props.languages.join(', ')})`
              : 'Find subtitles online'
        }}
      </Btn>
      <!-- The language filter comes from Settings → this media type; offer the
           unfiltered search when it finds nothing. -->
      <Btn
        v-if="props.languages.length && candidates?.length === 0 && !busy"
        ghost
        small
        @click="find([])"
      >
        Search all languages
      </Btn>
      <span v-if="note && !candidates" class="text-dim">{{ note }}</span>
      <span v-if="quotaLabel(quota)" class="font-mono text-[11px] text-dim">
        {{ quotaLabel(quota) }}
      </span>
    </div>

    <!-- In a dialog, not in the page: twenty-five candidates shoved the sources
         and the attribution a screen and a half down, and choosing one is a
         decision that deserves the foreground. -->
    <div
      v-if="candidates"
      class="fixed inset-0 z-40 flex items-start justify-center overflow-y-auto bg-black/60 p-6"
      @click="candidates = null"
    >
      <div
        ref="box"
        class="w-full max-w-[900px] rounded-lg border border-line bg-surface p-4"
        role="dialog"
        aria-modal="true"
        aria-labelledby="subs-title"
        @click.stop
      >
        <div class="flex items-start gap-3">
          <h2 id="subs-title" class="text-[17px] font-[650]">
            Subtitles for “{{ props.item.title }}”
          </h2>
          <Btn
            ref="field"
            ghost
            small
            class="ml-auto"
            aria-label="Close"
            @click="candidates = null"
          >
            ✕
          </Btn>
        </div>
        <p class="mt-1 text-dim">
          {{
            quotaLabel(quota) ||
            'Downloads are shared with everyone on this server unless you attach your own account in Settings.'
          }}
        </p>
        <p class="mt-1 text-warn" role="alert">{{ note }}</p>

        <div v-if="!candidates.length && props.languages.length && !busy" class="mt-2">
          <Btn ghost small @click="find([])">Search every language instead</Btn>
        </div>

        <ul class="mt-3 flex flex-col" role="list">
          <li
            v-for="candidate in candidates.slice(0, 25)"
            :key="candidate.file_id"
            class="flex flex-wrap items-center gap-2 border-b border-hairline py-1.5 last:border-0"
          >
            <span
              v-if="candidate.hash_match"
              class="rounded border border-teal px-1.5 py-0.5 font-mono text-[11px] text-teal"
              title="the provider has this exact file’s hash on this subtitle"
            >
              hash
            </span>
            <span class="rounded border border-line px-1.5 py-0.5 font-mono text-[11px] text-dim">
              {{ candidate.language ?? '?' }}
            </span>
            <span class="flex-1 truncate">{{ candidate.release_name ?? '(no name)' }}</span>
            <span class="font-mono text-[11px] text-dim">{{ candidate.downloads }} dl</span>
            <span v-if="candidate.rating" class="font-mono text-[11px] text-dim">
              ★ {{ candidate.rating.toFixed(1) }}
            </span>
            <span v-if="candidate.uploader" class="text-dim">by {{ candidate.uploader }}</span>
            <span
              v-if="drifts(candidate)"
              class="rounded border border-warn px-1.5 py-0.5 font-mono text-[11px] text-warn"
              :title="`timed for ${candidate.fps} fps; this file is ${props.fps?.toFixed(3)} fps`"
            >
              {{ candidate.fps }} fps
            </span>
            <Btn small :disabled="busy" @click="download(candidate)">Download</Btn>
          </li>
        </ul>
      </div>
    </div>
  </section>
</template>
