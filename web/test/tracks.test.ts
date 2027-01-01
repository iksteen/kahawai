import { expect, test } from 'vitest'

import type { Preference } from '../src/api/generated/model/preference.ts'
import { sourcePreferenceScope } from '../src/domain/source.ts'
import { langEq, resolveTracks, subtitleLabel } from '../src/domain/tracks.ts'

const scope = sourcePreferenceScope([{ source_id: 7, collection_item_id: 'copy-b' }], 7)
const audio = [{ language: 'eng' }, { language: 'jpn' }, { language: 'eng' }]
const resolve = (prefs: Preference[]) =>
  resolveTracks(prefs, 'shared-work', 'movies', 'eng', audio, scope)

test('a legacy numeric work preference cannot choose an index on another copy', () => {
  expect(
    resolve([
      { scope: 'shared-work', key: 'audio', value: '#2' },
      { scope: '', key: 'audio.movies', value: 'eng' },
    ]).audioTrack,
  ).toBe(0)
})

test('a numeric subtitle memory cannot suppress the shared language wishlist', () => {
  expect(
    resolve([
      { scope: 'shared-work', key: 'subs', value: '#2' },
      { scope: 'shared-work', key: 'subs.track', value: '42' },
      { scope: '', key: 'subs.movies', value: 'eng' },
      { scope: '', key: 'subs.mode.movies', value: 'on' },
    ]),
  ).toMatchObject({ subs: ['eng'], subTrack: null })
})

test('qualified exact audio and subtitle choices still outrank portable language choices', () => {
  expect(
    resolve([
      { scope: scope!, key: 'audio.track', value: '#2' },
      { scope: scope!, key: 'subs.track', value: '42' },
      { scope: 'shared-work', key: 'audio', value: 'jpn' },
      { scope: 'shared-work', key: 'subs', value: 'fra' },
    ]),
  ).toEqual({ audioTrack: 2, subs: ['fra'], whenOff: '', subTrack: 42 })
})

test('shared language choices remain portable across copies', () => {
  expect(
    resolve([
      { scope: 'shared-work', key: 'audio', value: 'jpn' },
      { scope: 'shared-work', key: 'subs', value: 'off' },
    ]),
  ).toEqual({ audioTrack: 1, subs: [], whenOff: '', subTrack: null })
})

test.each([
  { name: 'unset is off, with forced lines', mode: undefined, subs: [], whenOff: '' },
  { name: 'on follows the languages', mode: 'on', subs: ['eng'], whenOff: '' },
  { name: 'forced keeps them out of it', mode: 'forced', subs: [], whenOff: '' },
  { name: 'none shows nothing', mode: 'none', subs: [], whenOff: 'none' },
])('the media type’s mode: $name', ({ mode, subs, whenOff }) => {
  expect(
    resolve([
      { scope: '', key: 'subs.movies', value: 'eng' },
      // Another media type's mode is another media type's business.
      { scope: '', key: 'subs.mode.anime', value: 'none' },
      ...(mode ? [{ scope: '', key: 'subs.mode.movies', value: mode }] : []),
    ]),
  ).toMatchObject({ subs, whenOff })
})

test('a language is matched whole, however it is spelled', () => {
  for (const same of ['en', 'eng', 'EN', 'en-GB', 'en_US']) expect(langEq(same, 'en')).toBe(true)
  expect(langEq('ger', 'de')).toBe(true)
  expect(langEq('fil', 'fi')).toBe(false)
  expect(langEq('fi', 'fil')).toBe(false)
  expect(langEq(null, 'en')).toBe(false)
  expect(langEq('not a tag', 'en')).toBe(false)
})

test('a title’s own choice beats the mode, either way', () => {
  const none = { scope: '', key: 'subs.mode.movies', value: 'none' }
  const title = (key: string, value: string) => ({ scope: 'shared-work', key, value })
  // Its language, that is. Where there is none of it, None is still none.
  expect(resolve([none, title('subs', 'fra')])).toMatchObject({ subs: ['fra'], whenOff: 'none' })
  expect(resolve([none, title('subs', 'off')])).toMatchObject({ subs: [], whenOff: '' })
  expect(resolve([title('subs', 'off'), title('subs.mode', 'none')])).toMatchObject({
    subs: [],
    whenOff: 'none',
  })
  // Left over from an earlier None, it says nothing about a language.
  expect(resolve([title('subs', 'fra'), title('subs.mode', 'none')])).toMatchObject({
    subs: ['fra'],
    whenOff: '',
  })
})

test('a downloaded subtitle ID remains an exact source preference', () => {
  expect(resolve([{ scope: scope!, key: 'subs.track', value: '-42' }]).subTrack).toBe(-42)
})

test('several English rows are told apart by name, else by what they are', () => {
  const row = { language: 'en', format: 'pgs', origin: 'embedded', delivery: 'overlay' }
  expect(subtitleLabel({ ...row, label: 'English [SDH]', hearing_impaired: true })).toBe(
    'en · English [SDH] · pgs',
  )
  expect(subtitleLabel({ ...row, forced: true })).toBe('en · forced · pgs')
  expect(subtitleLabel(row)).toBe('en · pgs')
  // A name that leaves the kind out does not hide it.
  expect(subtitleLabel({ ...row, label: 'English', forced: true })).toBe(
    'en · English · forced · pgs',
  )
  // A download's label is a release name, not a description.
  expect(
    subtitleLabel({ ...row, origin: 'downloaded', format: 'srt', label: 'Silo.S01E01.WEB' }),
  ).toBe('en · srt · downloaded')
})

test('what the hub worked out itself is called probable', () => {
  const row = {
    language: 'en',
    format: 'pgs',
    origin: 'embedded',
    delivery: 'overlay',
    guessed: true,
  }
  expect(subtitleLabel({ ...row, forced: true })).toBe('en · probably forced · pgs')
  expect(subtitleLabel({ ...row, label: 'English', hearing_impaired: true })).toBe(
    'en · English · probably SDH · pgs',
  )
  // The text read from that track is the same lines.
  expect(
    subtitleLabel({
      ...row,
      format: 'srt',
      origin: 'ocr',
      delivery: 'text',
      hearing_impaired: true,
    }),
  ).toBe('en · probably SDH · srt · ocr')
})
