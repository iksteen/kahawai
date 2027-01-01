import type { PlaybackStreams } from '../api/generated/model/playbackStreams.ts'
import type { TrackListing } from '../api/generated/model/trackListing.ts'
import { forcedSubtitle } from './subtitles.ts'
import { FORCED_ONLY, NO_SUBTITLES } from './tracks.ts'

/// The shapes the pickers show. Structural rather than imported: the hub sends
/// these inside a source's streams, and this only ever lists them.
export type AudioChoice = { codec: string; channels: number; language?: string | null }
export type VideoChoice = {
  codec: string
  width: number
  height: number
  display_width?: number | null
  display_height?: number | null
  orientation?: string | null
}

/// What is being played and with which tracks.
///
/// Nine slots in the component, all describing one thing: the lists arrive from
/// one fetch, a switch moves a selection and the verdict and the epoch
/// together, and a restart moves the epoch alone. As nine they could disagree —
/// the audio picker showing a track the verdict says is not being served.
export type Tracks = {
  subs: TrackListing[]
  /// What the viewer chose: a track's id as a string, `FORCED_ONLY`, or
  /// `NO_SUBTITLES`; null until something has. A string because it is a
  /// `<select>` value.
  subPick: string | null
  /// The id of the track that is SHOWING, `''` for none. Never set on its own:
  /// it follows from the pick, the audio and the list, so a forced track cannot
  /// outlive the audio it belongs to.
  subKey: string
  audioList: AudioChoice[]
  audio: number
  videoList: VideoChoice[]
  video: number
  /// Bumped whenever the run's origin moves, so the <track> URL reloads with
  /// the new cue shift and the renderers rebuild.
  epoch: number
  /// What the hub says it is actually serving, which a track switch re-plans.
  streams: PlaybackStreams | null
  /// The live tap yielded nothing; use the flattened .vtt instead. Cleared
  /// whenever the chosen track changes.
  vttFallback: boolean
}

/// The live track choice at the moment a restart replaced the session, so the
/// remounted picture can put the viewer back where they WERE — not where the
/// preferences they started with would put them. The prefs the page holds are
/// a snapshot from session start; a subtitle picked mid-episode lives only
/// here and on the server, and re-resolving from the snapshot after a
/// recovery/stand-by/caps restart silently reverted it.
export type CarriedTracks = {
  audio: number
  video: number
  /// The PICK, not the track it led to. Off is as much a choice as any track:
  /// a viewer who turned subtitles off mid-film must not get them back because
  /// the wishlist would have picked some, and a forced track showing under it
  /// must not come back as a track they asked for. Null when nothing had been
  /// chosen yet, which leaves the preferences to decide.
  subPick: string | null
  embeddedSub?: number
  sourceFingerprint?: string
}

export type TrackEvent =
  | { type: 'lists-arrived'; audioList: AudioChoice[]; videoList: VideoChoice[] }
  | { type: 'audio-known'; audio: number }
  | { type: 'subtitles-arrived'; subs: TrackListing[] }
  /// From the picker, or from the opening choice — which must not override a
  /// selection the viewer already made.
  | { type: 'subtitle-chosen'; key: string; onlyIfUnset?: boolean }
  | { type: 'tracks-chosen'; audio: number; video: number }
  | { type: 'streams-known'; streams: PlaybackStreams }
  /// The run's origin moved: reload cues, rebuild renderers.
  | { type: 'run-moved' }
  | { type: 'tap-empty' }

export function initialTracks(streams: PlaybackStreams | null): Tracks {
  return {
    subs: [],
    subPick: null,
    subKey: '',
    audioList: [],
    audio: 0,
    videoList: [],
    video: 0,
    epoch: 0,
    streams,
    vttFallback: false,
  }
}

/// The forced track Off would show with the audio that is playing.
export function forcedFor(s: Tracks): TrackListing | null {
  return forcedSubtitle(s.subs, s.audioList[s.audio]?.language)
}

function showing(s: Tracks): string {
  if (s.subPick === null || s.subPick === NO_SUBTITLES) return ''
  if (s.subPick !== FORCED_ONLY) return s.subPick
  return String(forcedFor(s)?.id ?? '')
}

export function tracks(s: Tracks, e: TrackEvent): Tracks {
  const next = step(s, e)
  const subKey = showing(next)
  // A different track has its own tap; whatever the last one concluded about
  // the tap does not carry over.
  return subKey === next.subKey ? next : { ...next, subKey, vttFallback: false }
}

function step(s: Tracks, e: TrackEvent): Tracks {
  switch (e.type) {
    case 'lists-arrived':
      return { ...s, audioList: e.audioList, videoList: e.videoList }
    case 'audio-known':
      return { ...s, audio: e.audio }
    case 'subtitles-arrived':
      return { ...s, subs: e.subs }
    case 'subtitle-chosen':
      if (e.onlyIfUnset && s.subPick !== null) return s
      return { ...s, subPick: e.key }
    case 'tracks-chosen':
      return { ...s, audio: e.audio, video: e.video }
    case 'streams-known':
      return { ...s, streams: e.streams }
    case 'run-moved':
      return { ...s, epoch: s.epoch + 1 }
    case 'tap-empty':
      return { ...s, vttFallback: true }
  }
}
