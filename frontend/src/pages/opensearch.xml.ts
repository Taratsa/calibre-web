export async function GET() {
  const base = 'https://pustaka.taratsa.id';
  const instance = 'Pustaka Taratsa';
  const body = `<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>${instance}</ShortName>
  <Description>Cari buku langka Indonesia, zine, dan ebook akses terbuka di ${instance}</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <Image width="16" height="16" type="image/x-icon">${base}/favicon-16.ico</Image>
  <Image width="64" height="64" type="image/png">${base}/favicon-64.png</Image>
  <Url type="text/html" method="get" template="${base}/search/?q={searchTerms}"/>
  <Url type="application/opensearchdescription+xml" rel="self" template="${base}/opensearch.xml"/>
</OpenSearchDescription>
`;
  return new Response(body, { headers: { 'Content-Type': 'application/opensearchdescription+xml; charset=utf-8' } });
}
