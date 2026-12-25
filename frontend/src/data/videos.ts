import { readDataJson } from './load'

const rawData = readDataJson<{ totalPosts: number; videos: unknown[] }>('wordpress-videos', false)

export type VideoSource = 'youtube' | 'vimeo' | 'video' | 'archive'

export interface CrawledVideo {
  type: VideoSource
  id: string
  title: string
  date: string
  sourceUrl: string
  postId: number
  context: string
  embedUrl: string
  watchUrl: string
  channel?: string
  channelUrl?: string
  providerTitle?: string
  providerDescription?: string
  thumbnailUrl?: string
  /** Set for videos that did not come from the WordPress crawl (e.g. `mei-1998`). */
  collection?: string
  /** Catalogue page the entry was selected from, when that is not the video's own page. */
  catalogueUrl?: string
  /** Rights note published by the catalogue (e.g. public domain, or copyright and embedded by permission). */
  rightsNote?: string
  /** `false` when the owner disallows embedding: link to YouTube instead of an iframe. */
  embeddable?: boolean
}

export interface FilmVideo extends CrawledVideo {
  year: string
  thumbnail: string | null
  sourceLabel: string
  sourceDomain: string
  channelUrl: string
  providerTitle: string
  providerDescription: string
  /** Summary generated from the subtitle (`video-summaries.json`); used when the provider gives no description. */
  summary?: string
  /** Deleted or private at the source (`video-unavailable.json`): no thumbnail, player, or video structured data. */
  unavailable?: boolean
}

const summaries = readDataJson<Record<string, string>>('video-summaries', false)
const unavailableIds = new Set(readDataJson<string[]>('video-unavailable', false))
// Owner disallows embedding (oEmbed refuses it, or the record already says so): link to YouTube instead of an iframe.
const nonEmbeddableIds = new Set(readDataJson<string[]>('video-nonembed', false))

const entities: Record<string, string> = {
  '&amp;': '&',
  '&nbsp;': ' ',
  '&quot;': '"',
  '&#039;': "'",
  '&#39;': "'",
  '&apos;': "'",
  '&lt;': '<',
  '&gt;': '>',
  '&#8211;': '–',
  '&#8212;': '—',
  '&#8216;': '‘',
  '&#8217;': '’',
  '&#8220;': '“',
  '&#8221;': '”',
  '&#8230;': '…',
  '&hellip;': '…',
  '&ldquo;': '“',
  '&rdquo;': '”',
  '&lsquo;': '‘',
  '&rsquo;': '’',
}

export function decodeEntities(value: string) {
  return value
    .replace(/&(?:amp|nbsp|quot|apos|lt|gt|hellip|ldquo|rdquo|lsquo|rsquo);|&#(?:039|39|8211|8212|8216|8217|8220|8221|8230);/gi, (match) => {
      const normalized = match.toLowerCase()
      const known = Object.entries(entities).find(([key]) => key.toLowerCase() === normalized)
      return known?.[1] ?? match
    })
    .replace(/&#x([0-9a-f]+);/gi, (_, code) => String.fromCodePoint(Number.parseInt(code, 16)))
    .replace(/&#(\d+);/g, (_, code) => String.fromCodePoint(Number(code)))
    .replace(/\s+/g, ' ')
    .trim()
}

function thumbnailFor(video: CrawledVideo) {
  if (video.type === 'youtube') return `https://i.ytimg.com/vi/${encodeURIComponent(video.id)}/hqdefault.jpg`
  if (video.type === 'vimeo') return `https://vumbnail.com/${encodeURIComponent(video.id)}.jpg`
  if (video.type === 'archive') return `https://archive.org/services/img/${encodeURIComponent(video.id)}`
  return null
}

function httpUrl(value: string | undefined): string | null {
  if (!value) return null
  try {
    const url = new URL(value)
    return url.protocol === 'https:' || url.protocol === 'http:' ? value : null
  } catch {
    return null
  }
}

function domainFor(url: string) {
  try {
    return new URL(url).hostname.replace(/^www\./, '')
  } catch {
    return 'Sumber eksternal'
  }
}

function labelFor(type: VideoSource) {
  if (type === 'youtube') return 'YouTube'
  if (type === 'vimeo') return 'Vimeo'
  if (type === 'archive') return 'Internet Archive'
  return 'Video'
}

/**
 * Safety net against duplicates: keep only the first entry per video ID.
 * The crawler already de-duplicates, but the sitemap/HTML fallback path can
 * re-introduce a video if the same embed appears in more than one post.
 */
function dedupeById(items: FilmVideo[]) {
  const seen = new Set<string>()
  return items.filter((video) => {
    const key = `${video.type}:${video.id}`
    if (seen.has(key)) return false
    seen.add(key)
    return true
  })
}

export const videos: FilmVideo[] = dedupeById(
  // `videoseries` is a playlist embed the WordPress crawl mistook for a video ID.
  (rawData.videos as CrawledVideo[]).filter((video) => video.id !== 'videoseries').map((video) => {
    const watchUrl = httpUrl(video.watchUrl) ?? '/'
    return {
      ...video,
      title: decodeEntities(video.title) || 'Video tanpa judul',
      year: video.date?.slice(0, 4) || '—',
      sourceUrl: httpUrl(video.sourceUrl) ?? '/',
      watchUrl,
      embedUrl: httpUrl(video.embedUrl) ?? '',
      channelUrl: httpUrl(video.channelUrl) ?? watchUrl,
      catalogueUrl: httpUrl(video.catalogueUrl) ?? undefined,
      thumbnail: unavailableIds.has(video.id) ? null : httpUrl(video.thumbnailUrl) ?? thumbnailFor(video),
      summary: summaries[video.id],
      unavailable: unavailableIds.has(video.id),
      embeddable: video.embeddable === false || nonEmbeddableIds.has(video.id) ? false : video.embeddable,
      sourceLabel: labelFor(video.type),
      sourceDomain: domainFor(httpUrl(video.sourceUrl) ?? ''),
      channel: video.channel || 'Kanal tidak tersedia',
      providerTitle: decodeEntities(video.providerTitle || video.title),
      providerDescription: decodeEntities(video.providerDescription || ''),
    }
  }),
)

export const totalPosts = rawData.totalPosts
export const pageSize = 12
export const totalPages = Math.ceil(videos.length / pageSize)
