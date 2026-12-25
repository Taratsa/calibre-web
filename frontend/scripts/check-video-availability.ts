// Writes two lists of YouTube IDs to src/data:
//   video-unavailable.json: the video is gone (deleted or private). Its page stays, without a player, thumbnail or
//     video structured data.
//   video-nonembed.json: the video exists but refuses embedding (oEmbed 401/403: embedding disabled or sign-in
//     required). Its page links to YouTube instead of an iframe, and it leaves the video sitemap: Google reports a
//     player it cannot embed as a sitemap error (`allow_embed="no"` is deprecated and does not silence it).
// Both sitemap lists exist because Google reports a missing/unplayable video as a sitemap error. A video is listed
// only when its thumbnail and oEmbed answer; any other answer (429, 5xx, network error) keeps the previous verdict.
import { readFileSync, renameSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const dir = join(import.meta.dir, '..', 'src', 'data')
const goneOut = join(dir, 'video-unavailable.json')
const noEmbedOut = join(dir, 'video-nonembed.json')
const { videos } = JSON.parse(readFileSync(join(dir, 'wordpress-videos.json'), 'utf8')) as {
  videos: { type: string; id: string }[]
}

function load(path: string): Set<string> {
  try {
    return new Set(JSON.parse(readFileSync(path, 'utf8')) as string[])
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
    return new Set()
  }
}

const previousGone = load(goneOut)
const previousNoEmbed = load(noEmbedOut)

const status = async (url: string) => {
  try {
    return (await fetch(url, { signal: AbortSignal.timeout(20_000) })).status
  } catch {
    return 0
  }
}

type Verdict = 'ok' | 'gone' | 'nonembed'

async function probe(id: string): Promise<Verdict> {
  const keep: Verdict = previousGone.has(id) ? 'gone' : previousNoEmbed.has(id) ? 'nonembed' : 'ok'
  const thumbnail = await status(`https://i.ytimg.com/vi/${id}/hqdefault.jpg`)
  if (thumbnail !== 200 && thumbnail !== 404) return keep
  const oembed = await status(`https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D${id}`)
  if (thumbnail === 200) {
    if (oembed === 200) return 'ok'
    if (oembed === 401 || oembed === 403) return 'nonembed'
    return keep
  }
  if (oembed === 403 || oembed === 404) return 'gone'
  if (oembed === 200) return 'ok'
  return keep
}

const queue = [...new Set(videos.filter((video) => video.type === 'youtube').map((video) => video.id))]
const total = queue.length
const gone: string[] = []
const noEmbed: string[] = []
await Promise.all(Array.from({ length: 16 }, async () => {
  for (let id = queue.pop(); id !== undefined; id = queue.pop()) {
    const verdict = await probe(id)
    if (verdict === 'gone') gone.push(id)
    else if (verdict === 'nonembed') noEmbed.push(id)
  }
}))
writeFileSync(`${goneOut}.tmp`, `${JSON.stringify(gone.sort())}\n`)
renameSync(`${goneOut}.tmp`, goneOut)
writeFileSync(`${noEmbedOut}.tmp`, `${JSON.stringify(noEmbed.sort())}\n`)
renameSync(`${noEmbedOut}.tmp`, noEmbedOut)
console.log(`Unavailable: ${gone.length} of ${total} YouTube videos; not embeddable: ${noEmbed.length}`)
