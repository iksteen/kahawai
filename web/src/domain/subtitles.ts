/// Which subtitle track to show, and where its pixels come from.
///
/// The hub computes `delivery` per track FOR THE ASKING CLIENT (HUB-32a/b/c),
/// so everything here is about a listing that already knows what this browser
/// can be served — a masked run changes these answers, not just the wording.

import type { TrackListing } from '../api/generated/model/trackListing.ts'
import { subtitleKindOrder, type SubtitleKind } from './prefs.ts'
import { langEq } from './tracks.ts'

/// A forced SDH track is still only a subset of the dialogue: forced takes
/// precedence so the three choices stay exclusive. Track names are not flags.
export function subtitleKind(
  track: Pick<TrackListing, 'forced' | 'hearing_impaired'>,
): SubtitleKind {
  return track.forced ? 'forced' : track.hearing_impaired ? 'sdh' : 'regular'
}

/// A bitmap track: its cues are pictures, not text.
export const isImageSub = (track: Pick<TrackListing, 'format'>) =>
  ['pgs', 'vobsub', 'dvdsub'].includes(track.format)

/// HUB-32d: a styled script rendered server-side to display sets. Delivered as
/// an overlay like PGS, but from a captured source artifact rather than the live
/// session tap.
export const isRasterSub = (track: Pick<TrackListing, 'origin'>) => track.origin === 'raster'

type Pickable = Pick<
  TrackListing,
  'delivery' | 'format' | 'language' | 'forced' | 'hearing_impaired' | 'commentary'
>

/// Tracks that may be shown without being asked for by name. Only
/// CLIENT-RENDERED ones: silently forcing a burn is a video encode restart,
/// which neither a language preference nor "off" means. Burns are explicit
/// picks. A commentary track is never what either means.
const auto = (s: Pickable) =>
  !s.commentary && (s.delivery === 'text' || s.delivery === 'ass' || s.delivery === 'overlay')

/// The server's fidelity order (HUB-32a/d): the client's own ASS renderer
/// first, then a server-rasterised overlay, then flattened text.
const fidelity = (s: Pickable) => (s.delivery === 'ass' ? 0 : s.delivery === 'overlay' ? 1 : 2)

/// The lowest-ranked candidate, the first listed among equals.
const best = <T>(candidates: T[], rank: (candidate: T) => number): T | null =>
  candidates.length === 0 ? null : candidates.reduce((a, b) => (rank(b) < rank(a) ? b : a))

/// Codes that name no one language: undetermined, multiple, uncoded, none.
const UNKNOWN_LANGUAGE = ['und', 'mul', 'mis', 'zxx']

/// The forced track that belongs with the audio being played, or nothing.
///
/// Forced lines are the ones THIS audio leaves unexplained, so the audio's
/// language is the only one that can ask for them: English signs over Japanese
/// dialogue nobody translated help no one. Two unknown languages are not a
/// match either, they are two things nobody knows.
export function forcedSubtitle<T extends Pickable>(
  subs: T[],
  audioLanguage: string | null | undefined,
): T | null {
  const spoken = audioLanguage?.toLowerCase()
  if (!spoken || UNKNOWN_LANGUAGE.includes(spoken)) return null
  return best(
    subs.filter((s) => s.forced && auto(s) && langEq(s.language, spoken)),
    // One that also describes sounds is the second choice. Then pictures last:
    // they are only drawable from a live session's tap.
    (s) => (s.hearing_impaired ? 8 : 0) + (isImageSub(s) ? 4 : 0) + fidelity(s),
  )
}

/// The first track a language wishlist would choose, or nothing.
export function pickSubtitle<T extends Pickable>(
  wishlist: string[],
  subs: T[],
  kindOrder: readonly SubtitleKind[] = subtitleKindOrder(),
): T | null {
  // Within each preferred language, try the viewer's type order. Missing
  // types fall through to the next one; they never exclude other tracks.
  const kind = (s: T) => {
    const at = kindOrder.indexOf(subtitleKind(s))
    return at < 0 ? kindOrder.length : at
  }
  // Then by fidelity. Within one language the BEST reading wins, not whichever
  // row the listing happened to put first — otherwise a client with ASS masked
  // off would take the flattened VTT and never notice the rasterised track
  // right behind it.
  const rank = (s: T) => kind(s) * 3 + fidelity(s)
  for (const want of wishlist) {
    const eligible = subs.filter((s) => auto(s) && !isImageSub(s))
    const hit =
      want === 'any'
        ? best(eligible, rank)
        : best(
            eligible.filter((s) => langEq(s.language, want)),
            rank,
          )
    if (hit) return hit
  }
  return null
}
