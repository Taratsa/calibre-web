import type { FilmVideo } from '../data/videos'
import { videoDescription, videoUploadDate } from './video-seo'

const XML_HEADER = '<?xml version="1.0" encoding="UTF-8"?>'
const SITEMAP_NAMESPACE = 'http://www.sitemaps.org/schemas/sitemap/0.9'
const VIDEO_NAMESPACE = 'http://www.google.com/schemas/sitemap-video/1.1'
const SITE_URL = 'https://pustaka.taratsa.id'

function escapeXml(value: string): string {
  return value
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&apos;')
}

function trimText(value: string, maxLength: number): string {
  const text = value.replace(/\s+/g, ' ').trim()
  return text.length > maxLength ? `${text.slice(0, maxLength - 1).trimEnd()}…` : text
}

function videoUrl(video: FilmVideo): string {
  return `${SITE_URL}/video/${encodeURIComponent(video.id)}/`
}

export function renderVideoSitemap(videos: FilmVideo[]): string {
  const entries = videos.flatMap((video) => {
    // Google needs a thumbnail and a player it can embed. A video whose owner refuses embedding cannot be played in
    // Search results: leave it out (the page stays in the main sitemap), the deprecated allow_embed="no" attribute
    // does not prevent the reported sitemap error.
    if (!video.thumbnail || video.embeddable === false) return []

    const uploadDate = videoUploadDate(video)
    const publicationDate = uploadDate ? `<video:publication_date>${escapeXml(uploadDate)}</video:publication_date>` : ''
    const player = video.embedUrl ? `<video:player_loc>${escapeXml(video.embedUrl)}</video:player_loc>` : ''
    const description = trimText(videoDescription(video), 2048)
    const title = trimText(video.providerTitle, 100)
    return [`<url><loc>${escapeXml(videoUrl(video))}</loc><video:video><video:thumbnail_loc>${escapeXml(video.thumbnail)}</video:thumbnail_loc><video:title>${escapeXml(title)}</video:title><video:description>${escapeXml(description)}</video:description>${player}${publicationDate}</video:video></url>`]
  }).join('')

  return `${XML_HEADER}<urlset xmlns="${SITEMAP_NAMESPACE}" xmlns:video="${VIDEO_NAMESPACE}">${entries}</urlset>\n`
}
