import { jakartaDate, readablePassage } from './daily-passage';

describe('daily passage helpers', () => {
  test('changes date at midnight in Jakarta, not UTC', () => {
    expect(jakartaDate(new Date('2026-12-05T16:59:59Z'))).toBe('2026-12-05');
    expect(jakartaDate(new Date('2026-12-05T17:00:00Z'))).toBe('2026-12-06');
  });

  test('combines complete sentences and normalizes whitespace', () => {
    const body = 'Ini adalah sebuah kalimat pertama yang cukup panjang untuk dibaca.\nKalimat kedua menjelaskan lebih jauh tentang kehidupan masyarakat di masa itu.';
    expect(readablePassage(body)).toBe(body.replace('\n', ' '));
  });

  test('skips incomplete, noisy and excessively long text', () => {
    expect(readablePassage('Akhir kalimat yang tidak lengkap')).toBeNull();
    expect(readablePassage('angka 123 !!! '.repeat(20) + '.')).toBeNull();
    expect(readablePassage('panjang '.repeat(60) + '.')).toBeNull();
  });
});
