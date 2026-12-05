/**
 * Add the films of the MasasilaM catalogue (https://masasilam.com/film) to
 * src/data/wordpress-videos.json as `collection: "masasilam-film"` entries.
 *
 * Usage: bun scripts/import-masasilam-films.ts
 *
 * MasasilaM embeds each film from its source: an official YouTube upload or an
 * Internet Archive item. The public API redacts the YouTube URLs, so the video
 * ID comes from the source entry the site plays (the first non-trailer in
 * `videoSources`: its embed/thumbnail URL when present) and otherwise from the
 * anonymous watch handshake (`POST .../watch/authorize`, then
 * `GET .../watch/config` with the `msl_wsid` cookie it sets and the returned
 * `X-Watch-Jti`). Playback, thumbnail and uploader come from the source itself:
 * YouTube oEmbed or archive.org metadata. Pages link to the provider, and
 * `catalogueUrl`/`rightsNote` credit MasasilaM and its rights note.
 *
 * A film whose video is gone (oEmbed 404) is reported and left out.
 *
 * Idempotent: entries of this collection are rebuilt each run; a video that is
 * already present from another collection is skipped.
 */
const API = 'https://masasilam.com/api/films'
const COLLECTION = 'masasilam-film'
const USER_AGENT = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36'
const outputPath = new URL('../src/data/wordpress-videos.json', import.meta.url)

interface FilmSource {
  rawUrl?: string | null
  embedUrl?: string | null
  directUrl?: string | null
  thumbnailUrl?: string | null
  isTrailer?: boolean
}

interface Film {
  slug: string
  judul: string
  tahunRilis?: string
  deskripsi?: string
  catatan?: string
  videoSources?: FilmSource[]
}

interface Playable {
  type: 'youtube' | 'archive'
  id: string
}

interface ArchiveMetadata {
  is_dark?: boolean
  metadata?: {
    mediatype?: string
    'access-restricted-item'?: string
    creator?: string | string[]
  }
}

interface VideoEntry {
  type: string
  id: string
  title: string
  date: string
  sourceUrl: string
  postId: number
  context: string
  embedUrl: string
  watchUrl: string
  collection?: string
  channel?: string
  channelUrl?: string
  providerTitle?: string
  providerDescription?: string
  thumbnailUrl?: string
  catalogueUrl?: string
  rightsNote?: string
  embeddable?: boolean
}

const YOUTUBE_ID = /(?:youtube(?:-nocookie)?\.com\/(?:embed|v)\/|youtu\.be\/|img\.youtube\.com\/vi\/)([\w-]{11})/
const ARCHIVE_ID = /(?:\/items\/|archive\.org\/(?:embed|download|details)\/|services\/img\/)([^/?#]+)/

/** The video a source's URLs point at, or null when every URL is redacted. */
function playable(text: string | null | undefined): Playable | null {
  if (!text) return null
  const youtube = YOUTUBE_ID.exec(text)
  if (youtube) return { type: 'youtube', id: youtube[1] }
  if (text.includes('archive.org')) {
    const archive = ARCHIVE_ID.exec(text)
    if (archive) return { type: 'archive', id: archive[1] }
  }
  return null
}

/**
 * Ask the watch gate what the site itself plays. Anonymous visitors get a JTI
 * bound to the `msl_wsid` cookie the authorize call sets. The endpoint allows
 * roughly three calls per ten seconds and answers 429 past that, so calls are
 * spaced and a refusal is retried.
 */
const GATE_GAP_MS = 4000
let gateAt = 0
async function gateFetch(url: string, init: RequestInit) {
  for (let attempt = 1; attempt <= 3; attempt += 1) {
    const wait = gateAt + GATE_GAP_MS - Date.now()
    if (wait > 0) await Bun.sleep(wait)
    gateAt = Date.now()
    const response = await fetch(url, init)
    if (response.status !== 429) return response
    console.warn(`watch gate rate limited (${url.split('/api')[1]}), waiting`)
    await Bun.sleep(8000)
  }
  return null
}

async function watchSource(slug: string): Promise<Playable | null> {
  const referer = `https://masasilam.com/film/${slug}/tonton`
  const headers = {
    'User-Agent': USER_AGENT,
    Accept: 'application/json',
    Origin: 'https://masasilam.com',
    Referer: referer,
  }
  const authorize = await gateFetch(`${API}/${slug}/watch/authorize`, {
    method: 'POST',
    headers: { ...headers, 'Content-Type': 'application/json' },
    body: '{}',
  })
  if (!authorize?.ok) return null
  const cookie = authorize.headers.getSetCookie().map((value) => value.split(';')[0]).join('; ')
  const auth = (await authorize.json()) as { watchJti?: string }
  if (!auth.watchJti) return null
  const config = await gateFetch(`${API}/${slug}/watch/config`, {
    headers: { ...headers, 'X-Watch-Jti': auth.watchJti, ...(cookie ? { Cookie: cookie } : {}) },
  })
  if (!config?.ok) return null
  const body = (await config.json()) as { embedUrl?: string | null }
  return playable(body.embedUrl)
}

async function listFilms(): Promise<Film[]> {
  const films: Film[] = []
  for (let page = 0; ; page += 1) {
    const response = await fetch(`${API}?size=50&page=${page}`, { headers: { 'User-Agent': USER_AGENT } })
    if (!response.ok) throw new Error(`Film list request failed: HTTP ${response.status}`)
    const payload = (await response.json()) as { films?: Film[]; totalPages?: number }
    if (!Array.isArray(payload.films)) throw new Error('Film list has an unexpected shape')
    films.push(...payload.films)
    if (page + 1 >= (payload.totalPages ?? 1)) break
  }
  return films
}

async function filmDetail(slug: string): Promise<Film> {
  const response = await fetch(`${API}/${slug}`, { headers: { 'User-Agent': USER_AGENT } })
  if (!response.ok) throw new Error(`detail HTTP ${response.status}`)
  return (await response.json()) as Film
}

async function archiveInfo(id: string) {
  const response = await fetch(`https://archive.org/metadata/${encodeURIComponent(id)}`)
  if (!response.ok) throw new Error(`metadata HTTP ${response.status}`)
  const info = (await response.json()) as ArchiveMetadata
  const meta = info.metadata ?? {}
  if (info.is_dark || meta.mediatype !== 'movies' || meta['access-restricted-item'] === 'true') return null
  return { channel: (Array.isArray(meta.creator) ? meta.creator.join(', ') : meta.creator)?.trim() }
}

const films = await listFilms()
const data = JSON.parse(await Bun.file(outputPath).text())
const kept = (data.videos as VideoEntry[]).filter((video) => video.collection !== COLLECTION)
const taken = new Set(kept.map((video) => `${video.type}:${video.id}`))

const added: VideoEntry[] = []
let skippedExisting = 0
for (const [index, film] of films.entries()) {
  // The site plays the FIRST non-trailer source; the rest are trailers or alternates.
  let detail = film
  try {
    detail = await filmDetail(film.slug)
  } catch (error) {
    console.warn(`detail failed for ${film.slug}, using the list entry: ${error instanceof Error ? error.message : error}`)
  }
  const source = (detail.videoSources ?? []).find((entry) => entry && entry.isTrailer !== true)
  const sourceText = source
    ? [source.embedUrl, source.rawUrl, source.directUrl, source.thumbnailUrl].filter(Boolean).join(' ')
    : ''
  const play = playable(sourceText) ?? (await watchSource(film.slug))
  console.log(`[${index + 1}/${films.length}] ${detail.judul} → ${play ? `${play.type}:${play.id}` : 'no source'}`)
  await Bun.sleep(200)
  if (!play) {
    console.warn(`Skipping "${film.judul}": no playable source`)
    continue
  }
  const key = `${play.type}:${play.id}`
  if (taken.has(key)) {
    skippedExisting += 1
    continue
  }

  const detailsUrl =
    play.type === 'archive'
      ? `https://archive.org/details/${play.id}`
      : `https://www.youtube.com/watch?v=${play.id}`
  const rightsNote = detail.catatan?.replace(/\s+/g, ' ').trim() || ''
  const entry: VideoEntry = {
    type: play.type,
    id: play.id,
    title: detail.judul,
    date: detail.tahunRilis ?? '',
    sourceUrl: detailsUrl,
    postId: 0,
    context: '',
    embedUrl: play.type === 'archive' ? `https://archive.org/embed/${play.id}` : `https://www.youtube.com/embed/${play.id}`,
    watchUrl: detailsUrl,
    collection: COLLECTION,
    providerTitle: detail.judul,
    providerDescription: detail.deskripsi?.replace(/\s+/g, ' ').trim() || '',
    catalogueUrl: `https://masasilam.com/film/${film.slug}`,
    ...(rightsNote ? { rightsNote } : {}),
  }

  try {
    if (play.type === 'archive') {
      const info = await archiveInfo(play.id)
      if (!info) {
        console.warn(`Skipping "${film.judul}": ${play.id} is not a public archive.org movie`)
        continue
      }
      entry.channel = info.channel || 'Internet Archive'
      entry.channelUrl = detailsUrl
      entry.thumbnailUrl = `https://archive.org/services/img/${play.id}`
    } else {
      const response = await fetch(
        `https://www.youtube.com/oembed?url=${encodeURIComponent(detailsUrl)}&format=json`,
        { headers: { 'User-Agent': USER_AGENT } },
      )
      if (!response.ok) throw new Error(`HTTP ${response.status}`)
      const meta = (await response.json()) as Record<string, unknown>
      if (typeof meta.author_name === 'string') entry.channel = meta.author_name.trim()
      if (typeof meta.author_url === 'string') entry.channelUrl = meta.author_url
      if (typeof meta.thumbnail_url === 'string') entry.thumbnailUrl = meta.thumbnail_url
    }
  } catch (error) {
    console.warn(`Skipping "${film.judul}" (${key}): ${error instanceof Error ? error.message : error}`)
    continue
  }

  taken.add(key)
  added.push(entry)
  await Bun.sleep(120)
}

await Bun.write(outputPath, `${JSON.stringify({ ...data, videos: [...kept, ...added] }, null, 2)}\n`)
console.log(
  `Added ${added.length} films (${skippedExisting} already present; ${kept.length} other videos kept)`,
)
