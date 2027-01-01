import { expect, test } from '@playwright/test'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

let work: string
let media: Buffer
test.beforeAll(() => {
  work = mkdtempSync(join(tmpdir(), 'kahawai-subtitle-kind-'))
  const path = join(work, 'fixture.mp4')
  execFileSync('ffmpeg', [
    '-hide_banner',
    '-loglevel',
    'error',
    '-f',
    'lavfi',
    '-i',
    'color=c=blue:s=160x90:r=10:d=30',
    '-c:v',
    'libx264',
    '-pix_fmt',
    'yuv420p',
    '-movflags',
    '+faststart',
    path,
  ])
  media = readFileSync(path)
})
test.afterAll(() => rmSync(work, { recursive: true, force: true }))

for (const { type, selected, fallback } of [
  { type: 'Regular', selected: '2', fallback: '3' },
  { type: 'SDH', selected: '3', fallback: '2' },
]) {
  test(`${type} subtitles: mode, fallback and manual choices`, async ({ page }, testInfo) => {
    const errors: string[] = []
    page.on('pageerror', (error) => errors.push(error.message))
    const token = `fixture.${Buffer.from(JSON.stringify({ username: 'fixture', admin: false })).toString('base64url')}.fixture`
    let prefs = [{ scope: '', key: 'subs.movies', value: 'en' }]
    const tracks = [
      { id: 1, forced: true, hearing_impaired: false },
      { id: 2, forced: false, hearing_impaired: false },
      { id: 3, forced: false, hearing_impaired: true },
    ].map((track) => ({
      ...track,
      commentary: false,
      item_id: 'film',
      origin: 'embedded',
      language: 'en',
      format: 'srt',
      delivery: 'text',
      label: null,
      machine: false,
      derived_from: null,
      stream_index: track.id,
      deletable: false,
      note: '',
    }))
    let available = tracks
    const source = {
      source_id: 1,
      collection_item_id: 'physical',
      media_entry_id: 'physical',
      streams: {
        audio: [
          { codec: 'aac', channels: 2, language: 'en' },
          { codec: 'aac', channels: 2, language: 'ja' },
        ],
        video: [{ codec: 'h264', width: 160, height: 90 }],
        subtitles: [],
      },
    }
    let starts = 0
    await page.route('**/api/v1/**', async (route) => {
      const request = route.request()
      const path = new URL(request.url()).pathname
      const json = (value: unknown) => route.fulfill({ json: value })
      if (path.endsWith('/bootstrap'))
        return json({ setup_required: false, setup_available: false })
      if (path.endsWith('/auth/refresh')) return json({ access_token: token, expires_in: 3600 })
      if (path.endsWith('/prefs')) {
        if (request.method() === 'PUT') {
          const pref = request.postDataJSON() as { scope: string; key: string; value: string }
          prefs = prefs.filter((old) => old.scope !== pref.scope || old.key !== pref.key)
          if (pref.value) prefs.push(pref)
          return json({ ok: true })
        }
        return json({ prefs })
      }
      if (path.endsWith('/account/opensubtitles')) return json({ configured: false })
      if (path.endsWith('/libraries'))
        return json([{ id: 'films', name: 'Films', media_type: 'movies', collection_ids: [] }])
      if (path.endsWith('/artwork')) return route.fulfill({ status: 404 })
      if (path.endsWith('/items/film'))
        return json({
          id: 'film',
          title: 'Fixture',
          kind: 'movie',
          year: 2026,
          copy_ids: [],
          representative_id: 'physical',
          played: false,
          metadata: { description: {}, provenance: {}, providers: {} },
          sources: [source],
          copies: [],
          chapters: [],
          segments: [],
          duration_ms: 30_000,
          negotiated: {
            source,
            subtitles: available,
            streams: { video: 'copy', audio: 'off', subtitles: [], cost: 'direct' },
          },
        })
      if (path === '/api/v1/playback/sessions') {
        starts++
        return json({
          session_id: `s${starts}`,
          source_id: 1,
          media_entry_id: 'physical',
          source_fingerprint: 'fixture',
          effective_start_ms: 0,
          stream_url: `/api/v1/playback/sessions/s${starts}/file.mp4`,
          content_type: 'video/mp4',
          mode: 'direct',
          duration_ms: 30_000,
          part_base_ms: 0,
          parts: 1,
          size: media.length,
          subtitle_listing: available,
          streams: { audio: 'off', video: 'copy', subtitles: [], cost: 'direct' },
        })
      }
      if (path.endsWith('/file.mp4'))
        return route.fulfill({ contentType: 'video/mp4', body: media })
      if (path.endsWith('.vtt'))
        return route.fulfill({
          contentType: 'text/vtt',
          body: 'WEBVTT\n\n00:00:00.000 --> 00:00:29.000\nSubtitle fixture\n',
        })
      if (request.method() === 'DELETE') return route.fulfill({ status: 204 })
      return json({})
    })

    await page.goto('/app/settings')
    const types = page.getByRole('group', { name: 'Preferred subtitle type' })
    const modes = page.getByRole('group', { name: 'subtitles', exact: true }).first()
    const saved = (key: string) => prefs.find((pref) => pref.key === key)?.value
    // Off, with forced lines, until turned on.
    await expect(modes.getByRole('button', { name: 'Off, forced only' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
    await modes.getByRole('button', { name: 'On', exact: true }).click()
    await expect.poll(() => saved('subs.mode.movies')).toBe('on')
    await types.getByRole('button', { name: type }).click()
    await expect.poll(() => saved('subs.kind')).toBe(type.toLowerCase())
    await page.reload()
    await expect(types.getByRole('button', { name: type })).toHaveAttribute('aria-pressed', 'true')
    await page.screenshot({
      path: testInfo.outputPath(`subtitle-settings-${type}.png`),
      fullPage: true,
    })

    await page.goto('/app/library/films/item/film/play')
    const picker = page.getByLabel('Subtitles', { exact: true })
    await expect(picker).toHaveValue(selected)
    // Three tracks, off with its forced lines, and none.
    await expect(picker.locator('option')).toHaveCount(5)
    available = tracks.filter((track) => String(track.id) !== selected)
    await page.reload()
    await expect(picker).toHaveValue(fallback)
    available = tracks
    await page.reload()
    await expect(picker).toHaveValue(selected)
    await page.locator('.videobox').hover()
    const manual = '1'
    await picker.selectOption(manual)
    await expect(picker).toHaveValue(manual)
    await expect
      .poll(
        () =>
          prefs.find((pref) => pref.scope === 'source:physical:1' && pref.key === 'subs.track')
            ?.value,
      )
      .toBe(manual)

    // A manual title choice still wins over the automatic order on reopen.
    await page.reload()
    await expect(picker).toHaveValue(manual)
    // If the remembered track disappears, the ordered preference takes over.
    available = tracks.filter((track) => String(track.id) !== manual)
    await page.reload()
    await expect(picker).toHaveValue(selected)

    // Off keeps the forced lines for this audio; None does not.
    available = tracks
    prefs = prefs.filter((pref) => pref.scope === '')
    await page.goto('/app/settings')
    await modes.getByRole('button', { name: 'Off, forced only' }).click()
    await expect.poll(() => saved('subs.mode.movies')).toBe('forced')
    expect(saved('subs.movies')).toBe('en')
    const vtt: string[] = []
    page.on('request', (request) => {
      if (request.url().includes('.vtt')) vtt.push(new URL(request.url()).pathname)
    })
    await page.goto('/app/library/films/item/film/play')
    await expect(picker).toHaveValue('')
    await expect(picker.locator('option').first()).toHaveText('Off · forced only (en)')
    await expect.poll(() => vtt.some((path) => path.endsWith('/1.vtt'))).toBe(true)
    await expect
      .poll(() =>
        page
          .locator('video')
          .evaluate((video: HTMLVideoElement) =>
            [...video.textTracks].some((track) => track.mode === 'showing' && track.cues?.length),
          ),
      )
      .toBe(true)
    await page.locator('.videobox').hover()
    await page.locator('.videobox').screenshot({ path: testInfo.outputPath(`off-${type}.png`) })
    await picker.selectOption('none')
    await expect(page.locator('video track')).toHaveCount(0)
    await expect
      .poll(() => prefs.find((pref) => pref.scope === 'film' && pref.key === 'subs.mode')?.value)
      .toBe('none')
    expect(prefs.find((pref) => pref.scope === 'film' && pref.key === 'subs')?.value).toBe('off')
    await page.reload()
    await expect(picker).toHaveValue('none')
    await expect(page.locator('video track')).toHaveCount(0)
    expect(errors).toEqual([])
  })
}
