import { expect, test, type Page } from '@playwright/test'
import { readdirSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const assets = resolve(dirname(fileURLToPath(import.meta.url)), '../../dist/assets')
const jassubChunk = readdirSync(assets).find((name) => /^jassub-[\w-]+\.js$/.test(name))
const jassubFont = readdirSync(assets).find((name) => /^default-[\w-]+\.woff2$/.test(name))

if (!jassubChunk) throw new Error(`production bundle has no JASSUB chunk in ${assets}`)
if (!jassubFont) throw new Error(`production bundle has no JASSUB font in ${assets}`)

type Violation = { directive: string; blocked: string }

async function recordViolations(page: Page) {
  await page.addInitScript(() => {
    const target = window as typeof window & { __kahawaiCspViolations?: Violation[] }
    target.__kahawaiCspViolations = []
    document.addEventListener('securitypolicyviolation', (event) => {
      target.__kahawaiCspViolations?.push({
        directive: event.effectiveDirective,
        blocked: event.blockedURI,
      })
    })
  })
}

async function violations(page: Page): Promise<Violation[]> {
  return page.evaluate(
    () =>
      (window as typeof window & { __kahawaiCspViolations?: Violation[] }).__kahawaiCspViolations ??
      [],
  )
}

test('the production SPA and its required browser capabilities run under CSP', async ({ page }) => {
  await recordViolations(page)
  const stylesheets: string[] = []
  const jassubResources: string[] = []
  page.on('response', (response) => {
    if (response.url().endsWith('.css') && response.ok()) stylesheets.push(response.url())
    if (
      response.ok() &&
      response.url().includes('/app/assets/') &&
      (/worker.*\.js$/.test(response.url()) || /\.(wasm|woff2)$/.test(response.url()))
    ) {
      jassubResources.push(response.url())
    }
  })

  const response = await page.goto('/app/')
  expect(response?.headers()['content-security-policy']).toBe(
    "default-src 'none'; base-uri 'none'; object-src 'none'; frame-src 'none'; frame-ancestors 'none'; form-action 'self'; script-src 'self' 'wasm-unsafe-eval'; script-src-attr 'none'; style-src-elem 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self'; media-src 'self' blob:; connect-src 'self' https://api.theintrodb.org; worker-src 'self' blob:;",
  )
  await expect(page.getByLabel('Username')).toBeVisible()
  expect(stylesheets.length).toBeGreaterThan(0)

  await page.evaluate(
    async ({ chunk, font }) => {
      const { default: JASSUB } = await import(`/app/assets/${chunk}`)
      const canvas = document.createElement('canvas')
      canvas.width = 320
      canvas.height = 180
      document.body.append(canvas)
      const renderer = new JASSUB({
        canvas,
        queryFonts: false,
        fonts: [`/app/assets/${font}`],
        subContent:
          '[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Liberation Sans,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,SEC-WEB-1\n',
      })
      await renderer.ready
      await renderer.manualRender(
        { expectedDisplayTime: performance.now(), width: 320, height: 180, mediaTime: 0.5 },
        true,
      )
      await renderer.destroy()
    },
    { chunk: jassubChunk, font: jassubFont },
  )

  expect(jassubResources.some((url) => /worker.*\.js$/.test(url))).toBe(true)
  expect(jassubResources.some((url) => url.endsWith('.wasm'))).toBe(true)
  expect(jassubResources.some((url) => url.endsWith('.woff2'))).toBe(true)

  await page.waitForTimeout(100)
  await expect
    .poll(() => violations(page), { message: 'the production app caused a CSP violation' })
    .toEqual([])

  const capabilities = await page.evaluate(async () => {
    const style = document.createElement('div')
    style.style.width = '37px'
    document.body.append(style)

    const image = new Image()
    const imageLoaded = new Promise<boolean>((done) => {
      image.onload = () => done(true)
      image.onerror = () => done(false)
    })
    image.src =
      'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M/wHwAF/gL+X2NDWQAAAABJRU5ErkJggg=='

    const blobWorker = new Worker(
      URL.createObjectURL(
        new Blob(['self.onmessage=()=>self.postMessage("ready")'], { type: 'text/javascript' }),
      ),
    )
    const workerReady = await new Promise<boolean>((done) => {
      blobWorker.onmessage = () => done(true)
      blobWorker.onerror = () => done(false)
      blobWorker.postMessage(null)
    })
    blobWorker.terminate()

    const video = document.createElement('video')
    video.src = URL.createObjectURL(new Blob([], { type: 'video/mp4' }))
    const mediaSettled = new Promise<boolean>((done) => {
      video.onloadedmetadata = () => done(true)
      // An empty MP4 is expected to fail decoding; reaching the media loader
      // without a CSP violation is the capability under test.
      video.onerror = () => done(true)
      setTimeout(() => done(false), 2_000)
    })
    video.load()

    return {
      dynamicStyle: getComputedStyle(style).width,
      dataImage: await imageLoaded,
      blobWorker: workerReady,
      blobMedia: video.src.startsWith('blob:'),
      mediaSettled: await mediaSettled,
    }
  })
  expect(capabilities).toEqual({
    dynamicStyle: '37px',
    dataImage: true,
    blobWorker: true,
    blobMedia: true,
    mediaSettled: true,
  })
  await page.waitForTimeout(100)
  expect(await violations(page)).toEqual([])
})

test('CSP blocks authority the application was not granted', async ({ page }) => {
  await recordViolations(page)
  await page.goto('/app/')
  await expect(page.getByLabel('Username')).toBeVisible()

  const blocked = await page.evaluate(async () => {
    const evalScript = document.createElement('script')
    evalScript.src = '/api/v1/security/eval-script.js'
    await new Promise<void>((done, reject) => {
      evalScript.onload = () => done()
      evalScript.onerror = () => reject(new Error('the allowed same-origin script did not load'))
      document.head.append(evalScript)
    })

    const inline = document.createElement('script')
    inline.textContent = 'globalThis.__kahawaiInlineExecuted = true'
    document.head.append(inline)

    let connected = true
    try {
      await fetch('https://example.invalid/sec-web-1')
    } catch {
      connected = false
    }
    return {
      evaluated: Boolean(
        (globalThis as typeof globalThis & { __kahawaiEvalExecuted?: boolean })
          .__kahawaiEvalExecuted,
      ),
      evalBlocked: Boolean(
        (globalThis as typeof globalThis & { __kahawaiEvalBlocked?: boolean }).__kahawaiEvalBlocked,
      ),
      inline: Boolean(
        (globalThis as typeof globalThis & { __kahawaiInlineExecuted?: boolean })
          .__kahawaiInlineExecuted,
      ),
      connected,
    }
  })
  expect(blocked).toEqual({
    evaluated: false,
    evalBlocked: true,
    inline: false,
    connected: false,
  })
  await expect
    .poll(() => violations(page))
    .toEqual(
      expect.arrayContaining([
        expect.objectContaining({ directive: 'script-src', blocked: 'eval' }),
        expect.objectContaining({ directive: 'script-src-elem', blocked: 'inline' }),
        expect.objectContaining({ directive: 'connect-src' }),
      ]),
    )
})

test('framing and MIME-sniffed script execution are refused', async ({ page }) => {
  await page.goto('/security/frame-probe')
  await expect(page.locator('body')).toHaveAttribute('data-probe-loaded', 'yes')
  expect(
    await page
      .locator('#probe')
      .evaluate((frame: HTMLIFrameElement) =>
        Boolean(frame.contentDocument?.querySelector('#app')),
      ),
  ).toBe(false)

  await page.goto('/app/')
  await expect(page.getByLabel('Username')).toBeVisible()
  const scriptBlocked = await page.evaluate(async () => {
    const script = document.createElement('script')
    script.src = '/api/v1/security/nosniff-script'
    const result = new Promise<boolean>((done) => {
      script.onload = () => done(false)
      script.onerror = () => done(true)
    })
    document.head.append(script)
    return result
  })
  expect(scriptBlocked).toBe(true)
  expect(
    await page.evaluate(() =>
      Boolean(
        (globalThis as typeof globalThis & { __kahawaiNosniffExecuted?: boolean })
          .__kahawaiNosniffExecuted,
      ),
    ),
  ).toBe(false)
})

test('the minimal permissions policy is delivered and understood by Chromium', async ({ page }) => {
  const response = await page.goto('/app/')
  expect(response?.headers()['permissions-policy']).toBe(
    'accelerometer=(), aria-notify=(), attribution-reporting=(), autoplay=(self), browsing-topics=(), camera=(), captured-surface-control=(), ch-device-memory=(), ch-downlink=(), ch-dpr=(), ch-ect=(), ch-prefers-color-scheme=(), ch-prefers-reduced-motion=(), ch-prefers-reduced-transparency=(), ch-rtt=(), ch-save-data=(), ch-ua=(), ch-ua-arch=(), ch-ua-bitness=(), ch-ua-form-factors=(), ch-ua-full-version=(), ch-ua-full-version-list=(), ch-ua-high-entropy-values=(), ch-ua-mobile=(), ch-ua-model=(), ch-ua-platform=(), ch-ua-platform-version=(), ch-ua-wow64=(), ch-viewport-height=(), ch-viewport-width=(), ch-width=(), clipboard-read=(), clipboard-write=(self), compute-pressure=(), cross-origin-isolated=(), deferred-fetch=(), deferred-fetch-minimal=(), digital-credentials-create=(), digital-credentials-get=(), display-capture=(), encrypted-media=(), focus-without-user-activation=(), fullscreen=(self), gamepad=(), geolocation=(), gyroscope=(), hid=(), identity-credentials-get=(), idle-detection=(), interest-cohort=(), join-ad-interest-group=(), keyboard-map=(), language-detector=(), language-model=(), local-fonts=(), local-network=(), local-network-access=(), loopback-network=(), magnetometer=(), media-playback-while-not-visible=(self), microphone=(), midi=(), on-device-speech-recognition=(), otp-credentials=(), payment=(), picture-in-picture=(self), private-aggregation=(), private-state-token-issuance=(), private-state-token-redemption=(), publickey-credentials-create=(), publickey-credentials-get=(), run-ad-auction=(), screen-wake-lock=(), serial=(), shared-storage=(), shared-storage-select-url=(), speaker-selection=(), storage-access=(), summarizer=(), sync-xhr=(), translator=(), unload=(), usb=(), web-app-installation=(), window-management=(), xr-spatial-tracking=()',
  )
  const policy = await page.evaluate(() => {
    const documentPolicy =
      (
        document as typeof document & {
          permissionsPolicy?: {
            allowsFeature(name: string): boolean
            features(): string[]
          }
          featurePolicy?: {
            allowsFeature(name: string): boolean
            features(): string[]
          }
        }
      ).permissionsPolicy ??
      (
        document as typeof document & {
          featurePolicy?: {
            allowsFeature(name: string): boolean
            features(): string[]
          }
        }
      ).featurePolicy
    if (!documentPolicy) throw new Error('Chromium exposes no Permissions Policy API')
    return {
      allowed: documentPolicy
        .features()
        .filter((feature) => documentPolicy.allowsFeature(feature))
        .sort(),
      autoplay: documentPolicy.allowsFeature('autoplay'),
      fullscreen: documentPolicy.allowsFeature('fullscreen'),
      camera: documentPolicy.allowsFeature('camera'),
      microphone: documentPolicy.allowsFeature('microphone'),
      geolocation: documentPolicy.allowsFeature('geolocation'),
    }
  })
  expect(policy).toEqual({
    allowed: [
      'autoplay',
      'clipboard-write',
      'fullscreen',
      'media-playback-while-not-visible',
      'picture-in-picture',
    ],
    autoplay: true,
    fullscreen: true,
    camera: false,
    microphone: false,
    geolocation: false,
  })
})

test('the match selector renders hub-served candidate box art under CSP', async ({ page }) => {
  await recordViolations(page)
  const png = Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=',
    'base64',
  )
  const access = `e30.${Buffer.from(JSON.stringify({ sub: 'admin', username: 'admin', admin: true, exp: Math.floor(Date.now() / 1000) + 900 })).toString('base64url')}.fixture`
  const item = {
    id: 'copy',
    kind: 'movie',
    title: 'X-Men',
    year: 2000,
    file_title: 'X-Men',
    file_year: 2000,
    match_confidence: 'auto',
    sources: 1,

    played: false,
    library_id: 'movies',
  }
  const record = {
    provider: 'tmdb',
    title: 'X-Men',
    year: 2000,
    description: {},
    media_type: 'movies',
    external_id: '1',
    namespace: 'movie',
    language: 'en',
  }
  await page.route('**/api/v1/**', async (route) => {
    const path = new URL(route.request().url()).pathname
    if (path.endsWith('/artwork')) {
      await route.fulfill({ contentType: 'image/png', body: png })
      return
    }
    const answer =
      path === '/api/v1/auth/refresh'
        ? { access_token: access, expires_in: 900 }
        : path === '/api/v1/bootstrap'
          ? { setup_required: false }
          : path === '/api/v1/catalogue/libraries'
            ? [
                {
                  id: 'movies',
                  name: 'Movies',
                  media_type: 'movies',
                  collection_ids: ['collection'],
                },
              ]
            : path === '/api/v1/catalogue/search'
              ? {
                  libraries: [
                    {
                      library: { id: 'movies', name: 'Movies', media_type: 'movies' },
                      items: {
                        items: [
                          {
                            ...item,
                            media_type: 'movies',
                            copy_ids: ['copy'],
                            representative_id: 'copy',
                            metadata: {},
                          },
                        ],
                        total: 1,
                        offset: 0,
                        limit: 100,
                      },
                      artists: null,
                      tracks: null,
                    },
                  ],
                }
              : path === '/api/v1/catalogue/libraries/movies/items/copy'
                ? { copies: [{ id: 'copy', title: 'X-Men', year: 2000, paths: ['X-Men.mkv'] }] }
                : {}
    await route.fulfill({ json: answer })
  })
  await page.route('**/admin/v1/enrich/items/copy**', (route) =>
    route.fulfill({
      json: new URL(route.request().url()).pathname.endsWith('/identities')
        ? []
        : {
            input: {
              item_id: 'copy',
              library_item_id: 'copy',
              title: 'X-Men',
              year: 2000,
              media_type: 'movies',
              revision: 1,
              manual: false,
              selected: ['record', record],
              sources: [],
            },
            candidates: [{ id: 'record', record, strength: 0, rejected: false }],
            metadata: { description: {} },
            entries: [],
          },
    }),
  )
  await page.goto('/app/library/movies')
  await page.getByRole('button', { name: /metadata.*X-Men/i }).click({ force: true })
  const poster = page
    .getByRole('dialog')
    .getByRole('button', { name: 'X-Men 2000 · tmdb' })
    .locator('img')
  await expect(poster).toBeVisible()
  await expect
    .poll(() =>
      poster.evaluate((image: HTMLImageElement) => image.complete && image.naturalWidth > 0),
    )
    .toBe(true)
  expect(await violations(page)).toEqual([])
})
