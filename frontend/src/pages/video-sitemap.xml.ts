import type { APIRoute } from 'astro'
import { videos } from '../data/videos'
import { renderVideoSitemap } from '../utils/video-sitemap'

export const GET: APIRoute = () => new Response(renderVideoSitemap(videos), {
  headers: {
    'Content-Type': 'application/xml; charset=utf-8',
    'Cache-Control': 'public, max-age=3600, stale-while-revalidate=86400',
  },
})
