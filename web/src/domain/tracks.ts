/// HUB-33: which audio and which subtitles a session opens with.
///
/// Three layers, most specific first, because a preference is not one thing:
/// "the commentary track of THIS film" has no language representation, "this
/// series in Japanese" is portable across episodes whose mux order differs, and
/// "anime in Japanese with English subtitles" is a standing rule about a kind
/// of media. Each layer exists because the one above it cannot say what it
/// says.

import type { Preference } from '../api/generated/model/preference.ts'
import { subtitleMode, SUBTITLE_MODE } from './prefs.ts'
import type { SourcePreferenceScope } from './source.ts'

export type AudioStream = { language?: string | null }

export type Resolved = {
  audioTrack: number
  /// The ordered language wishlist; `[]` leaves subtitles off.
  subs: string[]
  /// What "no track chosen" means here: forced lines still show, or nothing.
  whenOff: typeof FORCED_ONLY | typeof NO_SUBTITLES
  /// This item's exact remembered track, honoured only if it is still in the
  /// list the hub returned.
  subTrack: number | null
}

/// The two subtitle picks that name no track, as the player's selector spells
/// them. Off is the empty one: it shows the forced track for the audio, if any.
export const FORCED_ONLY = ''
export const NO_SUBTITLES = 'none'

/// A tag's language, in its shortest spelling and without region or script.
function primary(tag: string): string {
  try {
    return new Intl.Locale(tag.replaceAll('_', '-')).language
  } catch {
    return tag.toLowerCase()
  }
}

/// `en`, `eng` and `en-GB` are the same wish. `fi` and `fil` are not.
export function langEq(have: string | null | undefined, want: string): boolean {
  return !!have && primary(have) === primary(want)
}

export function resolveTracks(
  prefs: Preference[],
  seriesId: string,
  mediaType: string,
  originalLanguage: string | null | undefined,
  audio: AudioStream[],
  sourceScope: SourcePreferenceScope | null,
): Resolved {
  const get = (scope: string, key: string) =>
    prefs.find((p) => p.scope === scope && p.key === key)?.value
  // Legacy numeric choices can remain under a now-shared work ID after
  // copies coalesce. They have no portable meaning on another source.
  const shared = (key: string) => {
    const value = get(seriesId, key)?.trim()
    return value?.startsWith('#') || /^-?\d+$/.test(value ?? '') ? undefined : value
  }
  const list = (value?: string) =>
    (value ?? '')
      .split(',')
      .map((s) => s.trim().toLowerCase())
      .filter(Boolean)

  // Audio, most specific first: THIS item's exact track (two English tracks —
  // feature and commentary — are common, so language cannot express the
  // choice), then the series language memory, then the ordered per-type list.
  let audioTrack: number | undefined
  const exact = sourceScope === null ? undefined : get(sourceScope, 'audio.track')
  if (exact?.startsWith('#')) {
    const at = Number(exact.slice(1))
    if (at >= 0 && at < audio.length) audioTrack = at
  }
  const remembered = shared('audio')
  if (audioTrack !== undefined) {
    // The exact item preference already decided.
  } else if (remembered) {
    const at = audio.findIndex((a) => langEq(a.language, remembered))
    if (at >= 0) audioTrack = at
  }
  if (audioTrack === undefined) {
    // 'original' is the standing backstop: the implicit final entry of every
    // audio wishlist, and the whole list when none is set.
    const wish = list(get('', `audio.${mediaType}`))
    if (!wish.includes('original')) wish.push('original')
    for (const want of wish) {
      const language = want === 'original' ? originalLanguage : want
      if (!language) continue
      const at = audio.findIndex((a) => langEq(a.language, language))
      if (at >= 0) {
        audioTrack = at
        break
      }
    }
  }

  // Subtitles: the memory ('off' | 'any' | a language), else the media type's
  // mode over its language list. A title's own mode only says which kind of
  // off its 'off' is: spelled separately, because a client that does not know
  // it would read a `subs` of "none" as Norwegian.
  const remembers = shared('subs')
  const languages = list(get('', `subs.${mediaType}`))
  const standing = subtitleMode(get('', `${SUBTITLE_MODE}.${mediaType}`), languages)
  const subs =
    remembers === 'off' ? [] : remembers ? [remembers] : standing === 'on' ? languages : []
  // A language the title remembers and this item lacks is no kind of off, so
  // what happens then is the standing mode's to say.
  const none = remembers === 'off' ? get(seriesId, SUBTITLE_MODE) === 'none' : standing === 'none'
  // Top precedence (subtitle unification): THIS item's exact track id — the
  // only spelling that can name a specific downloaded or OCR row.
  const exactSub = sourceScope === null ? undefined : get(sourceScope, 'subs.track')
  const subTrack = exactSub && /^-?\d+$/.test(exactSub) ? Number(exactSub) : null
  return {
    audioTrack: audioTrack ?? 0,
    subs,
    whenOff: none ? NO_SUBTITLES : FORCED_ONLY,
    subTrack,
  }
}

/// One uniform label across origins; delivery adds the honest suffix — a burn
/// restarts the session, and `none` renders disabled.
export function subtitleLabel(track: {
  language?: string | null
  format: string
  origin: string
  delivery: string
  label?: string | null
  forced?: boolean
  hearing_impaired?: boolean
  commentary?: boolean
  guessed?: boolean
}): string {
  // An embedded track's own name often says what it is ("English [SDH]"). When
  // it does not, the flags do: several rows named "English" are otherwise
  // indistinguishable. A download's label is its release name, which says
  // nothing of the kind and runs long.
  const own = track.origin === 'embedded' ? (track.label?.trim() ?? '') : ''
  const kind = [
    track.forced && !/forced/i.test(own) ? 'forced' : '',
    track.hearing_impaired && !/\b(sdh|cc)\b|hearing/i.test(own) ? 'SDH' : '',
    track.commentary && !/commentary/i.test(own) ? 'commentary' : '',
  ]
    .filter(Boolean)
    .join(', ')
  // HUB-32e: what the hub worked out itself is likely, not certain.
  const named = own ? ` · ${own}` : ''
  const name = kind ? `${named} · ${track.guessed ? 'probably ' : ''}${kind}` : named
  const origin =
    track.origin === 'sidecar'
      ? ' · file'
      : track.origin === 'downloaded'
        ? ' · downloaded'
        : track.origin === 'ocr'
          ? ' · ocr'
          : track.origin === 'raster'
            ? ' · typeset'
            : ''
  const delivery =
    track.delivery === 'burn' ? ' · burn-in' : track.delivery === 'none' ? ' · unavailable' : ''
  return `${track.language ?? 'unknown'}${name} · ${track.format}${origin}${delivery}`
}
