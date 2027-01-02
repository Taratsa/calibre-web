import { expect, test } from 'bun:test';
import { mailDate, mailSubject, quoteBlocks } from './memorial';

test('only the list own tag is removed from a subject', () => {
  const list = { slug: 'yamaha-scorpio', name: 'Yamaha Scorpio' };
  expect(mailSubject('Re: [yamaha_scorpio] Tangki', list)).toBe('Re: Tangki');
  expect(mailSubject('[L] Kabar [OOT] hari ini', list)).toBe('[L] Kabar [OOT] hari ini');
  expect(mailSubject('[Yamaha-Scorpio]  ', list)).toBe('[Yamaha-Scorpio]');
  expect(mailSubject('', list)).toBe('(tanpa subjek)');
});

test('dates keep their precision and unknown text is left alone', () => {
  expect(mailDate('2012-11-02 22:30')).toBe('2 Nov 2012, 22.30');
  expect(mailDate('2002-02-08')).toBe('8 Feb 2002');
  expect(mailDate('2011-06')).toBe('Jun 2011');
  expect(mailDate('2011-13')).toBe('2011-13');
  expect(mailDate('kemarin')).toBe('kemarin');
});

test('quotations are grouped and no line is lost', () => {
  const body = 'halo\n> a\n>> b\n\njawab';
  const blocks = quoteBlocks(body);
  expect(blocks.map((b) => b.quoted)).toEqual([false, true, false]);
  expect(blocks.map((b) => b.text).join('\n')).toBe(body);
});
