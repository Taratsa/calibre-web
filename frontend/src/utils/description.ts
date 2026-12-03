import { decodeHTML } from 'entities'


interface HtmlTag {
  name: string
  end: number
  closing: boolean
  declaration: boolean
  selfClosing: boolean
}

function tagAt(input: string, start: number): HtmlTag | null {
  if (input[start] !== '<') return null
  if (input.startsWith('<!--', start)) {
    const close = input.indexOf('-->', start + 4)
    return { name: '', end: close === -1 ? input.length : close + 3, closing: false, declaration: true, selfClosing: true }
  }
  if (input.startsWith('<!', start) || input.startsWith('<?', start)) {
    let quote = ''
    for (let i = start + 2; i < input.length; i++) {
      const char = input[i]
      if (quote) {
        if (char === quote) quote = ''
      } else if (char === '"' || char === "'") {
        quote = char
      } else if (char === '>') {
        return { name: '', end: i + 1, closing: false, declaration: true, selfClosing: true }
      }
    }
    return null
  }

  let cursor = start + 1
  const closing = input[cursor] === '/'
  if (closing) cursor++
  const nameStart = cursor
  while (cursor < input.length && /[a-z0-9:-]/i.test(input[cursor])) cursor++
  if (cursor === nameStart || !/[a-z]/i.test(input[nameStart])) return null
  const name = input.slice(nameStart, cursor)
  let quote = ''
  let lastNonSpace = cursor
  for (; cursor < input.length; cursor++) {
    const char = input[cursor]
    if (quote) {
      if (char === quote) quote = ''
    } else if (char === '"' || char === "'") {
      quote = char
    } else if (char === '>') {
      return { name, end: cursor + 1, closing, declaration: false, selfClosing: !closing && input[lastNonSpace] === '/' }
    } else if (!/\s/.test(char)) {
      lastNonSpace = cursor
    }
  }
  return null
}

function hasMarkup(input: string): boolean {
  for (let cursor = 0; cursor < input.length;) {
    const start = input.indexOf('<', cursor)
    if (start === -1) return false
    if (tagAt(input, start)) return true
    cursor = start + 1 + (input.codePointAt(start + 1)! > 0xffff ? 2 : 1)
  }
  return false
}

function endOfActiveElement(input: string, from: number, name: string): number {
  for (let cursor = from; cursor < input.length;) {
    const start = input.indexOf('</', cursor)
    if (start === -1) return input.length
    const afterName = start + 2 + name.length
    const candidate = input.slice(start + 2, afterName)
    if (candidate.toLowerCase() === name && /[\s/>]/.test(input[afterName] ?? '>')) {
      const tag = tagAt(input, start)
      if (tag?.closing) return tag.end
    }
    cursor = start + 2
  }
  return input.length
}

function appendLineEnd(output: string, count: number): string {
  const existing = output.match(/\n*$/)?.[0].length ?? 0
  return existing >= count ? output : output + '\n'.repeat(count - existing)
}

function tidy(input: string): string {
  const lines = input.split('\n').map((line) => line.replace(/[^\S\n]+/g, ' ').trim())
  const out: string[] = []
  for (const line of lines) {
    if (!line && (!out.length || !out[out.length - 1])) continue
    out.push(line)
  }
  while (out.at(-1) === '') out.pop()
  return out.join('\n')
}

/** Convert Calibre's HTML description fragment to readable plain text, preserving paragraph breaks. */
export function descriptionToPlain(input: string): string {
  if (!hasMarkup(input)) return tidy(input.replace(/\r\n?/g, '\n'))

  let output = ''
  const normalized = input.replace(/\r\n?/g, '\n')
  for (let cursor = 0; cursor < normalized.length;) {
    if (normalized[cursor] === '<') {
      const tag = tagAt(normalized, cursor)
      if (tag) {
        if (tag.declaration) {
          cursor = tag.end
          continue
        }
        const name = tag.name.toLowerCase()
        if (!tag.closing && !tag.selfClosing && (name === 'script' || name === 'style')) {
          cursor = endOfActiveElement(normalized, tag.end, name)
          continue
        }
        if (!tag.closing) {
          if (name === 'li') {
            if (output && !/\n$/.test(output)) output = appendLineEnd(output, 1)
            output += '- '
          } else if (name === 'ul' || name === 'ol') {
            output = output.replace(/\n+$/, '\n')
          } else if (['p', 'div', 'section', 'article', 'blockquote', 'pre'].includes(name) || /^h[1-6]$/.test(name)) {
            output = appendLineEnd(output, 1)
          } else if (name === 'td' || name === 'th') {
            if (output && !/[ \n]$/.test(output)) output += ' '
          }
          if (name === 'br') output = appendLineEnd(output, 1)
          if (name === 'hr') output = appendLineEnd(output, 2)
        } else if (['li', 'div', 'tr', 'dd', 'dt'].includes(name)) {
          output = appendLineEnd(output, 1)
        } else if (['p', 'blockquote', 'pre', 'section', 'article'].includes(name)) {
          output = appendLineEnd(output, 2)
        } else if (name === 'td' || name === 'th') {
          if (output && !/[ \n]$/.test(output)) output += ' '
        }
        cursor = tag.end
        continue
      }
    }
    const char = normalized[cursor]
    if (char === '&') {
      const semicolon = normalized.indexOf(';', cursor + 1)
      if (semicolon !== -1 && semicolon - cursor <= 40) {
        const entity = normalized.slice(cursor, semicolon + 1)
        const decoded = decodeHTML(entity)
        if (decoded !== entity) {
          output += decoded
          cursor = semicolon + 1
          continue
        }
      }
    }
    const point = normalized.codePointAt(cursor)!
    const value = String.fromCodePoint(point)
    output += value === '\n' ? ' ' : value
    cursor += value.length
  }
  return tidy(output)
}
