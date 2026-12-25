// The public report form: what it holds, and forwarding it to the Rust backend (`POST /api/report`), which validates,
// rate-limits and stores it.

export interface ReportValues {
  book: string;
  kind: string;
  message: string;
  name: string;
  email: string;
  website: string;
}

export function emptyReport(book: string): ReportValues {
  return { book, kind: 'metadata', message: '', name: '', email: '', website: '' };
}

const MESSAGES: Record<string, string> = {
  book: 'Buku itu tidak ditemukan.',
  kind: 'Pilih jenis laporan.',
  message: 'Tulis penjelasan antara 10 dan 4.000 karakter.',
  name: 'Nama terlalu panjang.',
  email: 'Isi alamat surel yang benar. Surel wajib untuk laporan lisensi.',
  captcha: 'Verifikasi anti-bot gagal. Tunggu sampai kotaknya selesai, lalu kirim lagi.',
  rate: 'Terlalu banyak laporan dari jaringan Anda. Coba lagi nanti.',
  full: 'Antrean laporan sedang penuh. Kirim surel ke redaksi@taratsa.id.',
};
const UNAVAILABLE = 'Laporan belum dapat dikirim. Coba lagi, atau kirim surel ke redaksi@taratsa.id.';
const MAX_BODY_BYTES = 32 * 1024;

export type ReportResult =
  | { ok: true; values: ReportValues }
  | { ok: false; values: ReportValues; status: number; error: string };

export async function submitReport(request: Request): Promise<ReportResult> {
  const values = emptyReport('');
  const type = request.headers.get('content-type') ?? '';
  const length = Number(request.headers.get('content-length') ?? '0');
  if (!type.startsWith('application/x-www-form-urlencoded') || length > MAX_BODY_BYTES) {
    return { ok: false, values, status: 400, error: UNAVAILABLE };
  }
  const form = new URLSearchParams(await request.text());
  for (const key of Object.keys(values) as (keyof ReportValues)[]) values[key] = form.get(key) ?? '';

  // The backend rate-limits by visitor address; the proxy in front of Astro sets these.
  const headers = new Headers();
  for (const name of ['cf-connecting-ip', 'x-forwarded-for']) {
    const value = request.headers.get(name);
    if (value) headers.set(name, value);
  }
  try {
    const reply = await fetch(new URL('/api/report', process.env.BACKEND_URL || 'http://127.0.0.1:8084'), {
      method: 'POST',
      headers,
      body: new URLSearchParams({ ...values, 'cf-turnstile-response': form.get('cf-turnstile-response') ?? '' }),
      redirect: 'manual',
      signal: AbortSignal.timeout(10_000),
    });
    if (reply.status === 201) return { ok: true, values };
    const data = (await reply.json().catch(() => null)) as { error?: string } | null;
    return { ok: false, values, status: reply.status, error: MESSAGES[data?.error ?? ''] ?? UNAVAILABLE };
  } catch (error) {
    console.error('[report] backend unavailable', error);
    return { ok: false, values, status: 503, error: UNAVAILABLE };
  }
}
