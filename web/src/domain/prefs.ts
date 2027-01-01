/// The settings' own rules: what a language token may be, how a wishlist is
/// spelled, and what the subtitle ladder means.
///
/// Shared policies mirror the hub's parse; client selection preferences are
/// opaque to the hub. Every list is written back in the shape it was read in.

/// A language token, or the backstop. Two- and three-letter codes, because
/// both are in use and the hub accepts either.
const TOKEN = /^(original|[a-z]{2,3})$/

export function validToken(token: string): boolean {
  return TOKEN.test(token.trim().toLowerCase())
}

/// The permanent audio backstop: always in the list, never removable —
/// reorderable, because another language may be preferred above it.
export const ORIGINAL = 'original'

/// What the add box offers. Not a language database: the point is that the
/// common ones are one keystroke rather than a spelling test, and anything
/// else is still typeable.
const SUGGEST = [
  ORIGINAL,
  'en',
  'nl',
  'ja',
  'de',
  'fr',
  'es',
  'it',
  'pt',
  'sv',
  'da',
  'no',
  'fi',
  'pl',
  'ru',
  'zh',
  'ko',
]

/// The ones worth offering here: not already chosen, and never the audio
/// backstop on a subtitle list — there is no "original" subtitle track.
export function suggestions(chosen: string[], kind: 'audio' | 'subs'): string[] {
  return SUGGEST.filter(
    (token) => !chosen.includes(token) && !(kind === 'subs' && token === ORIGINAL),
  )
}

/// A stored wishlist, as a list. Audio always ends up with the backstop in it,
/// wherever the viewer has put it.
export function wishlist(stored: string, kind: 'audio' | 'subs'): string[] {
  const items = stored
    ? stored
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  if (kind === 'audio' && !items.includes(ORIGINAL)) return [...items, ORIGINAL]
  return items
}

/// And back into the one string the hub stores.
export function stored(items: string[]): string {
  return items.join(',')
}

export const SUBTITLE_KIND = 'subs.kind'
/// The two ways to subtitle a whole programme, and so the two a viewer can
/// prefer. Forced is not a third: it holds only the lines the audio does not
/// carry, which is what the MODE below decides about.
export const SUBTITLE_KINDS = [
  { value: 'regular', label: 'Regular', note: 'Full dialogue without sound descriptions.' },
  { value: 'sdh', label: 'SDH', note: 'Dialogue plus descriptions of sounds and speakers.' },
] as const
export type PreferredSubtitleKind = (typeof SUBTITLE_KINDS)[number]['value']
export type SubtitleKind = PreferredSubtitleKind | 'forced'

export const preferredSubtitleKind = (stored?: string): PreferredSubtitleKind =>
  stored === 'sdh' ? 'sdh' : 'regular'

/// The order a language wish tries the types in: the preferred one, the other,
/// and forced as the last reading it accepts.
export function subtitleKindOrder(stored?: string): SubtitleKind[] {
  return preferredSubtitleKind(stored) === 'sdh'
    ? ['sdh', 'regular', 'forced']
    : ['regular', 'sdh', 'forced']
}

/// What a title opens with when nothing about it has been chosen. Stored for
/// each media type as `subs.mode.<type>`, next to the languages in
/// `subs.<type>`, so turning subtitles off does not mean forgetting them.
export const SUBTITLE_MODE = 'subs.mode'
export const SUBTITLE_MODES = [
  {
    value: 'on',
    label: 'On',
    note: 'Subtitles in the first of your languages the file has.',
  },
  {
    value: 'forced',
    label: 'Off, forced only',
    note: 'Only the lines the audio leaves untranslated, such as foreign dialogue and signs, when the file has them in the language you are listening to.',
  },
  { value: 'none', label: 'None', note: 'Nothing at all, not even forced lines.' },
] as const
export type SubtitleMode = (typeof SUBTITLE_MODES)[number]['value']

/// Off with forced lines unless something else was chosen. With no language, On
/// has nothing to turn on.
export function subtitleMode(stored: string | undefined, languages: string[]): SubtitleMode {
  if (stored === 'none') return 'none'
  return stored === 'on' && languages.length > 0 ? 'on' : 'forced'
}

/// HUB-32: what to do with a styled subtitle track this client cannot render
/// faithfully, in the order to try.
export const ASS_RUNGS = {
  flatten: {
    name: 'plain text',
    note: 'fonts, colours and positions dropped. Works anywhere, costs nothing.',
  },
  overlay: {
    name: 'drawn on top',
    note: 'the server draws the styling and sends it as its own layer. Looks right, and the picture is untouched.',
  },
  burn: {
    name: 'burnt into the picture',
    note: 'exactly as the author made it, but the video has to be re-encoded to carry it.',
  },
} as const

export type AssRung = keyof typeof ASS_RUNGS

/// A permutation, always: whatever the stored value leaves out is appended,
/// mirroring the server's own parse. A ladder missing a rung would offer a
/// preference the hub does not have.
export function assLadder(stored: string): AssRung[] {
  const all = Object.keys(ASS_RUNGS) as AssRung[]
  const parsed = stored
    .split(',')
    .map((s) => s.trim())
    .filter((s): s is AssRung => (all as string[]).includes(s))
  return [...new Set([...parsed, ...all])]
}

/// The bandwidth box. Empty means no ceiling, which is a real answer and not a
/// missing one — so it is stored as an empty string rather than as a zero.
export function bandwidthValue(typed: string): string | null {
  const trimmed = typed.trim()
  if (trimmed === '') return ''
  const kbps = Number(trimmed)
  if (!Number.isFinite(kbps) || kbps <= 0 || !Number.isInteger(kbps)) return null
  return String(kbps)
}
