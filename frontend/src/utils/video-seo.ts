import type { FilmVideo } from '../data/videos'

/** A useful fallback when the source catalogue has no provider description. */
export function videoDescription(video: FilmVideo): string {
  const sourceDescription = video.providerDescription.trim() || video.summary
  if (sourceDescription) return sourceDescription

  const channel = video.channel && video.channel !== 'Kanal tidak tersedia'
    ? ` dari ${video.channel}`
    : ''
  const title = video.providerTitle.trim().replace(/[.!?…]+$/, '')
  return `${title}. Video ${video.sourceLabel}${channel}.`
}

/** Google accepts an ISO 8601 upload date; omit malformed catalogue dates. */
export function videoUploadDate(video: FilmVideo): string | undefined {
  const date = new Date(video.date)
  return Number.isNaN(date.valueOf()) ? undefined : date.toISOString()
}

/**
 * Pixel size of the video's `og:image`, or null when it is not known. YouTube's `hqdefault.jpg` is always 480x360;
 * other hosts (Internet Archive, Vimeo) serve sizes we have not measured, so no size is declared for them rather than
 * the 1200x630 the page layout assumes for its own cards.
 */
export function thumbnailSize(video: Pick<FilmVideo, 'thumbnail'>): { width: number; height: number } | null {
  return video.thumbnail && /^https:\/\/i\.ytimg\.com\/vi\/[^/]+\/hqdefault\.jpg$/.test(video.thumbnail)
    ? { width: 480, height: 360 }
    : null
}

export function videoMetaDescription(video: FilmVideo, maxLength = 200): string {
  const description = videoDescription(video)
  return description.length > maxLength
    ? `${description.slice(0, maxLength - 1).trimEnd()}…`
    : description
}
