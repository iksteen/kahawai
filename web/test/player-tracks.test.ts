import { expect, test } from 'vitest'
import { initialTracks, tracks, type TrackEvent } from '../src/domain/player-tracks.ts'
import type { PlaybackStreams } from '../src/api/generated/model/playbackStreams.ts'
import type { TrackListing } from '../src/api/generated/model/trackListing.ts'

const run = (...events: TrackEvent[]) => events.reduce(tracks, initialTracks(null))
const sub = (id: number, over: Partial<TrackListing> = {}) =>
  ({ id, delivery: 'text', format: 'srt', origin: 'embedded', ...over }) as TrackListing

test('the opening choice does not override one the viewer made', () => {
  // The lists and the remembered pick arrive on separate round trips; if the
  // viewer picked something while they were in flight, that wins.
  const chosen = run({ type: 'subtitle-chosen', key: '9' })
  const after = tracks(chosen, { type: 'subtitle-chosen', key: '4', onlyIfUnset: true })
  expect(after.subKey).toBe('9')
  // With nothing chosen it applies.
  expect(tracks(run(), { type: 'subtitle-chosen', key: '4', onlyIfUnset: true }).subKey).toBe('4')
})

test('changing track forgets what the last tap concluded', () => {
  // Otherwise one track falling back to the flattened .vtt puts every later
  // track on that path for the rest of the session.
  const fell = run({ type: 'subtitle-chosen', key: '1' }, { type: 'tap-empty' })
  expect(fell.vttFallback).toBe(true)
  expect(tracks(fell, { type: 'subtitle-chosen', key: '2' }).vttFallback).toBe(false)
})

test('turning subtitles off is a choice, not an absence', () => {
  const off = run({ type: 'subtitle-chosen', key: '3' }, { type: 'subtitle-chosen', key: '' })
  expect(off.subKey).toBe('')
  // So the opening choice may not override it either.
  expect(tracks(off, { type: 'subtitle-chosen', key: '7', onlyIfUnset: true }).subKey).toBe('')
})

/// Akira's shape: two dubs, a full English track and an English forced one.
const dubbed = () =>
  run(
    {
      type: 'lists-arrived',
      audioList: [
        { codec: 'aac', channels: 2, language: 'ja' },
        { codec: 'aac', channels: 2, language: 'en' },
      ],
      videoList: [],
    },
    { type: 'audio-known', audio: 1 },
    {
      type: 'subtitles-arrived',
      subs: [sub(1, { language: 'en' }), sub(2, { language: 'en', forced: true })],
    },
  )

test('off shows the forced track for the audio, and follows the audio', () => {
  const off = tracks(dubbed(), { type: 'subtitle-chosen', key: '' })
  expect(off.subKey).toBe('2')
  // Nobody translated the Japanese dialogue: signs alone would be odd.
  const japanese = tracks(off, { type: 'tracks-chosen', audio: 0, video: 0 })
  expect(japanese.subKey).toBe('')
  expect(tracks(japanese, { type: 'tracks-chosen', audio: 1, video: 0 }).subKey).toBe('2')
  // The pick stayed "off" throughout; the track was never what was chosen.
  expect(japanese.subPick).toBe('')
})

test('none shows nothing, whatever the audio', () => {
  const none = tracks(dubbed(), { type: 'subtitle-chosen', key: 'none' })
  expect(none.subKey).toBe('')
  expect(tracks(none, { type: 'tracks-chosen', audio: 0, video: 0 }).subKey).toBe('')
})

test('a track chosen by hand stays when the audio changes', () => {
  const picked = tracks(dubbed(), { type: 'subtitle-chosen', key: '1' })
  expect(tracks(picked, { type: 'tracks-chosen', audio: 0, video: 0 }).subKey).toBe('1')
  // Including the forced one, once it is the viewer's own pick.
  const forced = tracks(dubbed(), { type: 'subtitle-chosen', key: '2' })
  expect(tracks(forced, { type: 'tracks-chosen', audio: 0, video: 0 }).subKey).toBe('2')
})

test('nothing shows before anything has been decided', () => {
  // Otherwise a forced track flashes up ahead of the preference that wins.
  expect(dubbed().subKey).toBe('')
})

test('a forced track that arrives by an audio switch gets its own tap', () => {
  const fell = run(
    {
      type: 'lists-arrived',
      audioList: [
        { codec: 'aac', channels: 2, language: 'ja' },
        { codec: 'aac', channels: 2, language: 'en' },
      ],
      videoList: [],
    },
    {
      type: 'subtitles-arrived',
      subs: [sub(2, { language: 'en', forced: true }), sub(3, { language: 'ja', forced: true })],
    },
    { type: 'subtitle-chosen', key: '' },
    { type: 'tap-empty' },
  )
  expect(fell).toMatchObject({ subKey: '3', vttFallback: true })
  expect(tracks(fell, { type: 'tracks-chosen', audio: 1, video: 0 })).toMatchObject({
    subKey: '2',
    vttFallback: false,
  })
})

test('a run moving bumps the epoch and touches nothing else', () => {
  const before = run(
    { type: 'subtitle-chosen', key: '5' },
    { type: 'tracks-chosen', audio: 2, video: 1 },
  )
  const after = tracks(before, { type: 'run-moved' })
  expect(after.epoch).toBe(before.epoch + 1)
  expect({ ...after, epoch: 0 }).toEqual({ ...before, epoch: 0 })
})

test('the verdict and the selection move independently', () => {
  const verdict: PlaybackStreams = { video: 'h264', audio: 'aac' } as PlaybackStreams
  const s = run(
    { type: 'tracks-chosen', audio: 3, video: 0 },
    { type: 'streams-known', streams: verdict },
  )
  expect(s.audio).toBe(3)
  expect(s.streams).toBe(verdict)
})

test('lists arriving do not disturb what is chosen', () => {
  const s = run(
    { type: 'tracks-chosen', audio: 2, video: 1 },
    { type: 'subtitle-chosen', key: '8' },
    { type: 'subtitles-arrived', subs: [sub(8)] },
    { type: 'lists-arrived', audioList: [{ codec: 'aac', channels: 2 }], videoList: [] },
  )
  expect(s.audio).toBe(2)
  expect(s.subKey).toBe('8')
  expect(s.subs.length).toBe(1)
})

test('the lists land in the pickers they belong to', () => {
  // Weaker than it looks, and worth being honest about: the two lists have
  // different shapes, so swapping them is a type error and `tsc -b` catches
  // it before this does. What this pins is dropping one of them.
  const s = run({
    type: 'lists-arrived',
    audioList: [{ codec: 'eac3', channels: 6, language: 'jpn' }],
    videoList: [{ codec: 'hevc', width: 1920, height: 1080 }],
  })
  expect(s.audioList).toEqual([{ codec: 'eac3', channels: 6, language: 'jpn' }])
  expect(s.videoList).toEqual([{ codec: 'hevc', width: 1920, height: 1080 }])
})

test('the resolved opening track outranks the slot it lands in', () => {
  // Whose answer this is, exactly: the CLIENT's, from `resolveTracks` over the
  // prefs and the stream list. The hub reports no opened-audio index at all —
  // `Session` and `PlaybackStreams` carry none — so a hub that clamps the index
  // it was given is not observable here, and this pins only that the resolved
  // choice replaces whatever the selector was showing.
  const s = run({ type: 'tracks-chosen', audio: 1, video: 0 }, { type: 'audio-known', audio: 2 })
  expect(s.audio).toBe(2)
  expect(s.video).toBe(0)
})
