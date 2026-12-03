import { descriptionToPlain } from './description'

describe('descriptionToPlain', () => {
  test('removes copied inline styling and empty non-breaking-space paragraphs', () => {
    const pasted = '<p><span style="color: rgba(0, 0, 0, 0.92); font-family: -apple-system, system-ui; white-space: pre-line; background-color: #fff">Digitalisasi oleh Kolektif Taratsa.</span></p><p><span style="color: #000">&nbsp;</span></p>'
    expect(descriptionToPlain(pasted)).toBe('Digitalisasi oleh Kolektif Taratsa.')
  })

  test('keeps paragraph, line-break and list structure as text', () => {
    expect(descriptionToPlain('<p>Satu</p><p>Dua<br>tiga</p><ul><li>empat</li><li>lima</li></ul>'))
      .toBe('Satu\n\nDua\ntiga\n- empat\n- lima')
  })

  test('decodes entities only when the source is markup', () => {
    expect(descriptionToPlain('<p>Tom &amp; Jerry&nbsp;pergi &#233;</p>')).toBe('Tom & Jerry pergi é')
    expect(descriptionToPlain('Tom &amp; Jerry')).toBe('Tom &amp; Jerry')
  })

  test('drops active content, comments and markup in quoted attributes', () => {
    expect(descriptionToPlain('<p>A<script>secret</script><style>secret</style><!-- secret -->B</p>')).toBe('AB')
    expect(descriptionToPlain('<p title="2 > 1">A</p>')).toBe('A')
  })

  test('preserves comparisons and typed line breaks', () => {
    expect(descriptionToPlain('5 < 6 > 4\nnext')).toBe('5 < 6 > 4\nnext')
  })
})
