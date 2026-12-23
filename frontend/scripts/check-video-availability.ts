// Writes src/data/video-unavailable.json: YouTube IDs whose video is gone (deleted or private). Their pages stay, but
// they leave the video sitemap and structured data, which Google otherwise reports as errors.
// A video is listed only when both its thumbnail and oEmbed refuse it; any other answer (429, 5xx, network error)
// keeps the previous verdict.
import { readFileSync, renameSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const dir = join(import.meta.dir, '..', 'src', 'data')
const out = join(dir, 'video-unavailable.json')
const { videos } = JSON.parse(readFileSync(join(dir, 'wordpress-videos.json'), 'utf8')) as {
  videos: { type: string; id: string }[]
}
let previous = new Set<string>()
try {
  previous = new Set(JSON.parse(readFileSync(out, 'utf8')) as string[])
} catch (error) {
  if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
}

const status = async (url: string) => {
  try {
    return (await fetch(url, { signal: AbortSignal.timeout(20_000) })).status
  } catch {
    return 0
  }
}

async function unavailable(id: string): Promise<boolean> {
  const thumbnail = await status(`https://i.ytimg.com/vi/${id}/hqdefault.jpg`)
  if (thumbnail === 200) return false
  if (thumbnail !== 404) return previous.has(id)
  const oembed = await status(`https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D${id}`)
  if (oembed === 403 || oembed === 404) return true
  return oembed === 200 ? false : previous.has(id)
}

const queue = [...new Set(videos.filter((video) => video.type === 'youtube').map((video) => video.id))]
const total = queue.length
const gone: string[] = []
await Promise.all(Array.from({ length: 16 }, async () => {
  for (let id = queue.pop(); id !== undefined; id = queue.pop()) {
    if (await unavailable(id)) gone.push(id)
  }
}))
writeFileSync(`${out}.tmp`, `${JSON.stringify(gone.sort())}\n`)
renameSync(`${out}.tmp`, out)
console.log(`Unavailable: ${gone.length} of ${total} YouTube videos`)
