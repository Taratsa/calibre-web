import { jsonLdText } from './jsonld'

describe('jsonLdText', () => {
  test('keeps the JSON intact and escapes only script-breaking characters', () => {
    expect(JSON.parse(jsonLdText({ name: 'A & B' }))).toEqual({ name: 'A & B' })
    expect(jsonLdText({ name: 'A & B' })).not.toContain('& B')
  })

  test('a closing script tag inside a title cannot end the element', () => {
    const text = jsonLdText({ name: '</script><img src=x onerror=alert(1)>' })
    expect(text).not.toContain('</script>')
    expect(text).not.toContain('<img')
    expect(text).toContain('\\u003c/script\\u003e')
    expect(JSON.parse(text).name).toBe('</script><img src=x onerror=alert(1)>')
  })
})
