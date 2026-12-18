/**
 * Fetch YouTube transcripts through a real Chrome tab when `yt-dlp` is blocked ("Sign in to confirm you're not a bot",
 * which is what every datacenter IP gets). It opens each watch page, expands the description, clicks "Show transcript"
 * and reads the `transcript-segment-view-model` rows, then writes src/data/video-transcripts/<id>.json in the same
 * shape and paragraph size as `enrich-video-transcripts.ts` ({ lang, lines: [[seconds, text], ...] }).
 *
 *   bun scripts/enrich-video-transcripts-browser.ts [--limit N] [--tabs 2] [--delay-ms 1500]
 *                                                   [--newest-first] [--id VIDEO_ID] [--retry-empty] [--port 9333]
 *
 * No dependency: a small DevTools-protocol client over Chrome's `--remote-debugging-port`. Resumable: a video that
 * already has a file is skipped. A video whose watch page loads but has no transcript panel (retried once) gets
 * `lines: []`; a page that did not load (blocked, network) writes nothing, so the next run retries it. Videos with only
 * music/applause markers are stored empty. A run of consecutive "no panel" results is treated as a possible block: the
 * empties of that run are deleted again (so a later run retries them), the crawler waits, and after
 * MAX_BLOCK_PAUSES pauses it stops (exit code 2) instead of filling the directory with false empties.
 *
 * `lang` is guessed from function-word counts (the panel names no language), as documented in AGENTS.md.
 */
import rawData from '../src/data/wordpress-videos.json'
import { existsSync, mkdirSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

type Line = [seconds: number, text: string]

const PARAGRAPH_CHARS = 280
/** Consecutive "no panel" pages that look like a block rather than captionless videos (28% of this library has none). */
const BLOCK_STREAK = 10
const BLOCK_PAUSE_MS = 10 * 60 * 1000
const MAX_BLOCK_PAUSES = 3

const ID_WORDS = new Set('yang dan di ini itu dengan untuk dari tidak ada juga kita saya dia mereka akan sudah bisa karena jadi apa ke pada dalam kami sebagai adalah ya nggak gak aja banget sih lagi kalau'.split(' '))
const EN_WORDS = new Set('the and of to is in that it you was for on are with as this have be at not but they we what so just like about there your'.split(' '))

function arg(name: string) {
  const index = process.argv.indexOf(`--${name}`)
  return index === -1 ? undefined : process.argv[index + 1]
}
const log = (message: string) => console.log(`${new Date().toISOString()} ${message}`)

export function paragraphs(rows: Array<[string, string]>): Line[] {
  const lines: Line[] = []
  let start = 0
  let buffer = ''
  for (const [stamp, raw] of rows) {
    const text = raw.replace(/\s+/g, ' ').trim()
    if (!text) continue
    if (!buffer) start = stamp.split(':').map(Number).reduce((total, part) => total * 60 + part, 0)
    buffer = buffer ? `${buffer} ${text}` : text
    if (buffer.length >= PARAGRAPH_CHARS) {
      lines.push([start, buffer])
      buffer = ''
    }
  }
  if (buffer) lines.push([start, buffer])
  return lines
}

export function guessLanguage(text: string): 'id' | 'en' {
  let id = 0
  let en = 0
  for (const word of text.toLowerCase().match(/[a-z']+/g) ?? []) {
    if (ID_WORDS.has(word)) id += 1
    if (EN_WORDS.has(word)) en += 1
  }
  return en > id * 3 ? 'en' : 'id'
}

/** True when nothing but music/applause tags and filler remains: not a transcript. */
export function onlyNoise(text: string) {
  return text.replace(/\[[^\]]*\]|foreign|thank you/gi, '').replace(/\s+/g, ' ').trim().length < 400
}

// --------------------------------------------------------------------------------------------- DevTools protocol

interface Settled {
  resolve: (value: unknown) => void
  reject: (error: Error) => void
}

interface EvaluateResult {
  result: { value?: unknown }
  exceptionDetails?: { exception?: { description?: string } }
}
interface DevtoolsMessage {
  id?: number
  method?: string
  result?: unknown
  error?: { message: string }
  params?: { args?: Array<{ value?: unknown }> }
}

class Page {
  private next = 0
  private waiting = new Map<number, Settled>()
  private loaded: Array<() => void> = []
  /** The last playability answer the page got from YouTube (the page itself retries a blocked player). */
  playerStatus = ''

  private constructor(private socket: WebSocket) {
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(String(event.data)) as DevtoolsMessage
      if (message.id !== undefined) {
        const pending = this.waiting.get(message.id)
        this.waiting.delete(message.id)
        if (message.error) pending?.reject(new Error(message.error.message))
        else pending?.resolve(message.result)
      } else if (message.method === 'Page.loadEventFired') {
        for (const done of this.loaded.splice(0)) done()
      } else if (message.method === 'Runtime.consoleAPICalled') {
        const args = message.params?.args ?? []
        const text = args.map((arg) => String(arg.value ?? '')).join(' ')
        if (text.startsWith('YTPLAYER ')) this.playerStatus = text.slice('YTPLAYER '.length)
      }
    })
    socket.addEventListener('close', () => {
      for (const pending of this.waiting.values()) pending.reject(new Error('DevTools socket closed'))
      this.waiting.clear()
    })
  }

  static async open(port: number) {
    const response = await fetch(`http://127.0.0.1:${port}/json/new?about:blank`, { method: 'PUT' })
    const target = (await response.json()) as { webSocketDebuggerUrl: string }
    const socket = new WebSocket(target.webSocketDebuggerUrl)
    const opened = Promise.withResolvers<void>()
    socket.addEventListener('open', () => opened.resolve())
    socket.addEventListener('error', () => opened.reject(new Error('cannot open DevTools socket')))
    await opened.promise
    const page = new Page(socket)
    await page.send('Runtime.enable')
    await page.send('Page.enable')
    await page.send('Page.addScriptToEvaluateOnNewDocument', { source: SHIM })
    await page.send('Network.enable')
    // The video itself and images are not needed to read a transcript; they are most of the bandwidth.
    await page.send('Network.setBlockedURLs', { urls: ['*googlevideo.com*', '*.jpg*', '*.webp*', '*.png*', '*ytimg.com*'] })
    return page
  }

  send(method: string, params: object = {}): Promise<unknown> {
    const id = (this.next += 1)
    const { promise, resolve, reject } = Promise.withResolvers<unknown>()
    this.waiting.set(id, { resolve, reject })
    this.socket.send(JSON.stringify({ id, method, params }))
    return promise
  }

  async goto(url: string, timeoutMs = 30000) {
    this.playerStatus = ''
    const loaded = Promise.withResolvers<void>()
    this.loaded.push(loaded.resolve)
    await this.send('Page.navigate', { url })
    await Promise.race([loaded.promise, Bun.sleep(timeoutMs)])
  }

  /** Evaluate `expression` in the page. `T` is what the page script returns: it is our own script, not external input. */
  async evaluate<T>(expression: string, timeoutMs = 60000): Promise<T> {
    const answer = (await Promise.race([
      this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }),
      Bun.sleep(timeoutMs).then(() => {
        throw new Error('evaluate timed out')
      }),
    ])) as EvaluateResult
    if (answer.exceptionDetails) throw new Error(answer.exceptionDetails.exception?.description ?? 'page script failed')
    return answer.result.value as T
  }

  close() {
    this.socket.close()
  }
}

type Grab =
  | { state: 'ok'; rows: Array<[string, string]> }
  | { state: 'empty' | 'nopanel' | 'blocked' | 'unavailable' | 'unloaded' }

/**
 * One quick check of the watch page, run with no `await` so a document swap cannot strand a pending evaluation. It
 * expands the description and clicks "Show transcript" once per document (the page is a single-page app, so the
 * driver may see several documents for one navigation).
 */
const CHECK = `(() => {
  const text = document.body?.innerText ?? '';
  // The cookie/consent wall (consent.youtube.com) replaces the page shortly after it loads; accept it once.
  if (location.hostname === 'consent.youtube.com' || /Before you continue to YouTube/i.test(document.title)) {
    const accept = [...document.querySelectorAll('button')].find((b) => /^accept all$/i.test((b.innerText || '').trim()));
    if (accept) {
      accept.click();
      return { state: 'consent' };
    }
    return { state: 'blocked' };
  }
  if (/confirm you.re not a bot|unusual traffic/i.test(text)) return { state: 'blocked' };
  if (/video unavailable|isn.t available|private video|has been removed|been terminated/i.test(text)) return { state: 'unavailable' };
  const rows = [...document.querySelectorAll('transcript-segment-view-model')]
    .map((s) => [
      (s.querySelector('.ytwTranscriptSegmentViewModelTimestamp')?.textContent ?? '').trim(),
      (s.querySelector('[role="text"]')?.textContent ?? '').trim(),
    ])
    .filter((r) => r[1] && r[0]);
  if (rows.length) return { state: 'ok', rows };
  if (!document.querySelector('ytd-watch-metadata')) return { state: 'loading' };
  document.querySelector('#expand')?.click();
  if (!window.__ytClicked) {
    const button = [...document.querySelectorAll('button')].find((b) => /show transcript/i.test(b.innerText || b.getAttribute('aria-label') || ''));
    if (!button) return { state: 'nopanel' };
    button.click();
    window.__ytClicked = true;
    return { state: 'loading' };
  }
  return { state: 'waiting' };
})()`

type Check =
  | { state: 'ok'; rows: Array<[string, string]> }
  | { state: 'loading' | 'waiting' | 'consent' }
  | { state: 'empty' | 'nopanel' | 'blocked' | 'unavailable' }

async function grab(page: Page, id: string): Promise<Grab> {
  const started = Date.now()
  await page.goto(`https://www.youtube.com/watch?v=${id}`, 15000)
  let clickedAt = 0
  for (let poll = 0; poll < 20; poll += 1) {
    let check: Check
    try {
      check = await page.evaluate<Check>(CHECK, 5000)
    } catch {
      // The document was replaced between calls; the next poll reads the new one.
      await Bun.sleep(300)
      continue
    }
    if (check.state === 'ok') return check
    if (check.state === 'blocked' || check.state === 'unavailable' || check.state === 'nopanel') return check
    if (check.state === 'consent') {
      clickedAt = 0
      await Bun.sleep(1500)
      continue
    }
    if (check.state === 'waiting') {
      clickedAt ||= poll
      // The panel opens within a second or two; an empty one after this long has no transcript.
      if (poll - clickedAt > 8) return { state: 'empty' }
    }
    await Bun.sleep(400)
  }
  log(`${id} gave up after ${Date.now() - started} ms`)
  return { state: 'unloaded' }
}

// ------------------------------------------------------------------------------------------------------- browser

/**
 * Installed before the watch page's own scripts. The page is a single-page app that replaces the document when the
 * player loads, which killed the debugger's evaluation ("Inspected target navigated or closed"); this makes the
 * player never start its playback (the transcript does not need it). The playability answers the page itself works
 * out are kept in `console.log` lines, which DevTools reports as `Runtime.consoleAPICalled` after a document swap.
 */
const SHIM = `(() => {
  const note = (prefix, answer) => {
    const status = answer?.playabilityStatus?.status ?? '';
    if (status) console.log('YTPLAYER ' + prefix + ' ' + status + ' ' + (answer?.playabilityStatus?.reason ?? ''));
  };
  const orig = window.fetch;
  window.fetch = async (input, init) => {
    const url = typeof input === 'string' ? input : input?.url ?? '';
    if (url.includes('/youtubei/v1/player')) {
      const response = await orig(input, init);
      try {
        note('fetch', await response.clone().json());
      } catch {}
      return response;
    }
    return orig(input, init);
  };
  const open = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function (method, url, ...rest) {
    this.__ytPlayer = typeof url === 'string' && url.includes('/youtubei/v1/player');
    return open.call(this, method, url, ...rest);
  };
  const send = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function (body) {
    if (this.__ytPlayer) {
      this.addEventListener('load', () => {
        try {
          note('xhr', JSON.parse(this.responseText));
        } catch {}
      });
    }
    return send.call(this, body);
  };
})();`

/** A stable profile: the consent choice lives in its cookies, so it is answered once, not on every run. */
function profileDirectory() {
  const base = process.env.XDG_CACHE_HOME ?? join(process.env.HOME ?? tmpdir(), '.cache')
  return join(base, 'pustaka', 'yt-chrome')
}

async function launchChrome(port: number) {
  const profile = profileDirectory()
  mkdirSync(profile, { recursive: true })
  const child = Bun.spawn(
    [
      'nice', '-n', '10',
      Bun.which('google-chrome') ?? 'google-chrome',
      '--headless=new', '--no-sandbox', '--disable-gpu', '--mute-audio', '--no-first-run',
      '--autoplay-policy=user-gesture-required', '--lang=en-US',
      `--remote-debugging-port=${port}`, `--user-data-dir=${profile}`, 'about:blank',
    ],
    { stdout: 'ignore', stderr: 'ignore' },
  )
  for (let attempt = 0; attempt < 40; attempt += 1) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/json/version`)
      if (response.ok) return { child, profile }
    } catch {
      // not up yet
    }
    await Bun.sleep(500)
  }
  child.kill()
  throw new Error('Chrome did not start')
}

// --------------------------------------------------------------------------------------------------------- main

async function main() {
  const outDir = new URL('../src/data/video-transcripts/', import.meta.url).pathname
  mkdirSync(outDir, { recursive: true })
  const only = arg('id')
  const limit = Number(arg('limit') ?? Infinity)
  const tabs = Math.max(1, Number(arg('tabs') ?? 2))
  const delayMs = Number(arg('delay-ms') ?? 1500)
  const retryEmpty = process.argv.includes('--retry-empty')
  const port = Number(arg('port') ?? 9333)

  let todo = rawData.videos.filter((video) => {
    if (video.type !== 'youtube' || (only && video.id !== only)) return false
    const file = join(outDir, `${video.id}.json`)
    if (!existsSync(file)) return true
    return retryEmpty && JSON.parse(readFileSync(file, 'utf8')).lines.length === 0
  })
  if (process.argv.includes('--newest-first')) todo = todo.sort((a, b) => String(b.date ?? '').localeCompare(String(a.date ?? '')))
  todo = todo.slice(0, limit)
  log(`${todo.length} videos to fetch with ${tabs} tab(s)`)

  const chrome = await launchChrome(port)
  const pages = await Promise.all(Array.from({ length: tabs }, () => Page.open(port)))
  const stats = { saved: 0, empty: 0, skipped: 0, failed: 0 }
  /** Ids stored empty since the last video that had a transcript: they are the suspects if a block is detected. */
  let recentEmpty: string[] = []
  let pauses = 0
  let cursor = 0
  let stop = false
  const shutdown = () => {
    stop = true
  }
  process.on('SIGTERM', shutdown)
  process.on('SIGINT', shutdown)

  async function save(id: string, lang: string | null, lines: Line[]) {
    await Bun.write(join(outDir, `${id}.json`), `${JSON.stringify({ lang, lines })}\n`)
  }

  async function worker(page: Page) {
    while (!stop) {
      const index = cursor
      cursor += 1
      if (index >= todo.length) return
      const id = todo[index].id
      const started = Date.now()
      let outcome = '?'
      try {
        let result = await grab(page, id)
        if (result.state === 'nopanel' || result.state === 'unloaded') {
          await Bun.sleep(2000)
          result = await grab(page, id)
        }
        // The page's own player answer decides when the DOM shows no transcript: YouTube refused the video for this
        // address, so the empty panel means nothing and no file may be written.
        if (result.state !== 'ok' && /LOGIN_REQUIRED|CONTENT_CHECK_REQUIRED|^ERROR/.test(page.playerStatus)) {
          throw new Error(`blocked by YouTube (${page.playerStatus})`)
        }
        if (result.state === 'blocked') throw new Error('blocked by YouTube')
        if (result.state === 'unloaded') {
          stats.skipped += 1
          outcome = 'did not load; left for the next run'
        } else if (result.state === 'ok') {
          const lines = paragraphs(result.rows)
          const text = lines.map((line) => line[1]).join(' ')
          if (!lines.length || onlyNoise(text)) {
            await save(id, null, [])
            stats.empty += 1
            outcome = 'no usable text'
          } else {
            recentEmpty = []
            const lang = guessLanguage(text)
            await save(id, lang, lines)
            stats.saved += 1
            outcome = `saved ${lang} ${lines.length} paragraphs`
          }
        } else if (result.state === 'unavailable') {
          await save(id, null, [])
          stats.empty += 1
          outcome = 'unavailable'
        } else {
          // `nopanel` / `empty`: a real page without a transcript, or the start of a block.
          recentEmpty.push(id)
          await save(id, null, [])
          stats.empty += 1
          outcome = `no transcript panel (${result.state})`
        }
      } catch (error) {
        stats.failed += 1
        outcome = `failed: ${error instanceof Error ? error.message : error}`
        // A refused player means every following video would fail the same way: stop now, write nothing, retry elsewhere.
        if (String(error).includes('blocked')) stop = true
      }
      log(`${id} ${outcome} (${Date.now() - started} ms)`)
      if (stop) return
      if (recentEmpty.length >= BLOCK_STREAK) {
        pauses += 1
        log(`${recentEmpty.length} pages in a row without a transcript: looks like a block (pause ${pauses}/${MAX_BLOCK_PAUSES})`)
        // These empties may be false: delete them so the next run retries them.
        for (const suspect of recentEmpty) if (suspect) rmSync(join(outDir, `${suspect}.json`), { force: true })
        recentEmpty = []
        if (pauses >= MAX_BLOCK_PAUSES) {
          stop = true
          return
        }
        await Bun.sleep(BLOCK_PAUSE_MS)
      }
      const done = stats.saved + stats.empty + stats.skipped + stats.failed
      if (done % 25 === 0) log(`processed ${done}/${todo.length} saved=${stats.saved} empty=${stats.empty} skipped=${stats.skipped} failed=${stats.failed}`)
      await Bun.sleep(delayMs)
    }
  }

  await Promise.all(pages.map(worker))
  for (const page of pages) page.close()
  chrome.child.kill()
  const early = stop && cursor < todo.length
  log(`done: saved=${stats.saved} empty=${stats.empty} skipped=${stats.skipped} failed=${stats.failed}${early ? ' (stopped early)' : ''}`)
  process.exit(early ? 2 : 0)
}

if (import.meta.main) await main()
