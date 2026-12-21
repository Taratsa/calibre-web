# Calibre-Web (Pustaka fork)

A browsing, reading and downloading site for a Calibre library, deployed at https://pustaka.taratsa.id. This fork
replaces upstream's Python application with a Rust backend and an Astro SSR frontend; Calibre's `metadata.db` stays
the source of truth, and no Flask/Python runs at runtime.

*Forked from [janeczku/calibre-web](https://github.com/janeczku/calibre-web), GPL v3. The upstream installation, pip
and Docker sections at the end describe the original project, not this fork.*

- **Backend** (`rust/backend`, axum): auth + TOTP 2FA, OPDS 1.2 and 2.0, signed downloads, Readium EPUB reader, PDF
  reader, OCR cache/API, admin pages, thumbnails, duplicate detection, clippings, full-text index jobs and a
  read-only PDF compression audit.
- **Public site** (`frontend/`, Astro SSR): catalog, advanced search, full-text and subtitle search, book/author/
  entity pages, clipping archive and video collection.
- **Search**: Luxir over the OCR/EPUB text and video subtitles; a trigram FTS5 index in `app.db` for OPDS search.
- **Deployment**: Docker Compose (Rust backend, Astro, Luxir), Caddy on the host, Cloudflare in front;
  `scripts/rebuildd.sh` reseeds and rebuilds the site when the library changes.

Docs: [AGENTS.md](AGENTS.md) (operations, decisions, measurements) ·
[rust/backend/README.md](rust/backend/README.md) (routes, design, env vars) · [DEPLOY.md](DEPLOY.md) (deployment).

## Layout

| Path | Contents |
|---|---|
| `rust/backend/` | the HTTP backend (axum): routes, auth, admin, readers, OCR, jobs, tests |
| `rust/taratsa_text/`, `rust/text_html/` | corpus analysis, tone/entities and the shared HTML chunker |
| `rust/rebuildd/` | host daemon that reseeds and rebuilds the Astro image |
| `frontend/` | Astro SSR public site and the seed scripts |
| `docker/`, `Dockerfile`, `docker-compose.yml`, `build-frontend.sh` | images and the build entry point |
| `library/`, `data/` | Calibre library (never edited by agents) and app data (app.db, ocr-cache, analysis) |

## Architecture

### Infrastructure

```mermaid
flowchart TB
    user["Browsers, OPDS clients, crawlers"]
    cf["Cloudflare CDN<br/>caches /files/*, /_astro/*, covers"]

    subgraph host["Host"]
        caddy["Caddy :80/:443<br/>path routing, cache headers"]
        rebuildd["rebuildd<br/>seed + image rebuild + recreate"]
        subgraph net["Docker: caddy_net + search_net"]
            rust["calibre-web-automated<br/>Rust axum :8084<br/>auth, admin, downloads, OPDS, readers, OCR, jobs"]
            astro["pustaka-astro<br/>Astro SSR on Bun :4321<br/>catalog and public pages"]
            luxir["luxir 0.2.0-dev<br/>text_chunks + video_chunks"]
        end
        lib[("library/<br/>metadata.db and book files")]
        data[("data/<br/>app.db, ocr-cache, analysis, clippings")]
        seed[("frontend/src/data<br/>seed snapshots")]
    end

    ocr["TurboOCR server<br/>GPU, TURBOOCR_URL"]

    user --> cf --> caddy
    caddy -->|"/admin /login /download /files /read /show /opds /cover /static /api/read /tasks /duplicates"| rust
    caddy -->|"public pages, sitemap, feeds"| astro
    astro -->|"BACKEND_URL"| rust
    astro -->|"search"| luxir
    rust -->|"index writes + admin"| luxir
    rust --- lib
    rust --- data
    rust -->|"PDF pages"| ocr
    rebuildd --> seed
    seed -->|"index snapshots baked into the image"| astro
    seed -->|"books/ bind mount + book-slugs.json"| rust
```

- **Cloudflare** caches only `/files/*` (immutable, one year), `/_astro/*` and covers; never `/download/*`,
  `/read/*`, `/show/*`, `/api/*` or `/opds*`.
- **Caddy** runs on the host (`/home/wibi/apps/caddy/Caddyfile`), not in compose.
- **Luxir** has no authentication: it lives only on the internal `search_net` (data `:9400`, admin `:9402`), no published ports.
- **TurboOCR** is an external GPU service; the app refuses to fall back to a local OCR model.

### Routing

| Path | Owner | Behaviour |
|---|---|---|
| `/`, `/book/*`, `/author/*`, `/search/`, `/search/text/`, `/data/`, `/kliping/`, `/video/`, `/entitas/` | Astro SSR | public pages; catalog search is in-process MiniSearch, text search queries Luxir |
| `/admin*`, `/login*`, `/me*`, `/tasks`, `/duplicates` | Rust | auth, admin pages, task list and duplicate management; `private, no-store` |
| `/download/<id>/<fmt>` | Rust | authorize, count once (anonymous = user 0), 302 to the signed `/files` URL |
| `/files/<id>/<fmt>/<version>/<sig>` | Rust | signed immutable bytes, `Cache-Control: public, max-age=31536000, immutable`; never counts |
| `/opds`, `/opds/*` | Rust | OPDS 1.2 Atom and OPDS 2.0 JSON by content negotiation, search, covers, downloads |
| `/read/*`, `/show/*`, `/api/read/*` | Rust | reader shells, Readium manifest/members, OCR cache and status API |
| `/book/<numeric id>/` | Rust | 301 to the canonical slug via `BOOK_SLUGS_PATH` |
| `/cover*`, `/series_cover/*`, `/static/*` | Rust | covers and generated cards, static assets |

### Data flow

- **Sources of truth.** `library/metadata.db` and the book files are Calibre's; `data/app.db` holds users, settings,
  downloads, task history, duplicates and clippings state; `data/ocr-cache` holds extracted text, with the corpus
  rebuild's per-book token caches and `corpus_inputs.json` manifest under `analysis/` beside the snapshots; clippings
  are Markdown files. Rust never alters Calibre's schema or password hashes.
- **Reseed is batch.** `seed.ts` reads metadata.db, app.db, the analysis stores, the OCR manifest and published
  clippings into `frontend/src/data`. Index snapshots are baked into the Astro image; the ~28k per-book JSON files
  are bind-mounted read-only. `rebuildd` runs the seed + image build + recreate after 90 s of library quiet.
- **Downloads are counted exactly once.** `/download` counts and redirects to a signed, versioned `/files` URL; the
  CDN serves that URL for a year, so `/files` must never count.
- **Search has three layers.** Catalog search is MiniSearch over `books.json` (Astro); `/search/text/` queries
  Luxir for passages inside books and subtitles; OPDS search uses the trigram FTS5 prefilter in `app.db`.
 - **Background work is a Rust queue.** OCR scans, corpus rebuilds, sentence tone/entities, full-text index,
  thumbnails and duplicate scans run as cancellable, idempotent jobs; a restart costs a re-run, not data. Corpus
  rebuilds reuse per-book token caches, skip unchanged inputs via the manifest, and still aggregate every cached input
  globally (only retokenization and no-op rebuilds are skipped).
- **PDF compression audit and single-book compression.** `/admin/pdf-audit` parses the largest N PDFs (default 500,
  `0` = every PDF; checkpoints every 10 books) and writes `analysis/pdf_audit.json`. Any book can be audited alone,
  or compressed with a Ghostscript pass into `processed_books/pdf_compression/<id>/` and downloaded; the library file
  is never modified.

## Upstream project documentation

The sections below are upstream Calibre-Web's README: they describe the original Python application and its pip and
LinuxServer installation paths. This fork is built and run with Docker Compose and the scripts above; the route,
data-model and operational notes are in [AGENTS.md](AGENTS.md) and [rust/backend/README.md](rust/backend/README.md).

## Installation

### Installation via pip (recommended)

1. **Create a virtual environment**: It’s essential to isolate your Calibre-Web installation to avoid dependency conflicts. You can create a virtual environment by running:
   ```
   python3 -m venv calibre-web-env
   ```
2. **Activate the virtual environment**:
   ```
   source calibre-web-env/bin/activate
   ```
3. **Install Calibre-Web**: Use pip to install the application:
   ```
   pip install calibreweb
   ```
4. **Install optional features**: For additional functionality, you may need to install optional features. Refer to [this page](https://github.com/janeczku/calibre-web/wiki/Dependencies-in-Calibre-Web-Linux-and-Windows) for details on what can be installed.
5. **Start Calibre-Web**: After installation, you can start the application with:
   ```
   cps
   ```

*Note: Users of Raspberry Pi OS may encounter installation issues. If you do, try upgrading pip and/or installing cargo as follows:*
   ```
   ./venv/bin/python3 -m pip install --upgrade pip
   sudo apt install cargo
   ```

### Important Links
- For additional installation examples, check the following:
   - [Manual installation](https://github.com/janeczku/calibre-web/wiki/Manual-installation)
   - [Linux Mint installation](https://github.com/janeczku/calibre-web/wiki/How-To:-Install-Calibre-Web-in-Linux-Mint-19-or-20)
   - [Cloud Provider setup](https://github.com/janeczku/calibre-web/wiki/How-To:-Install-Calibre-Web-on-a-Cloud-Provider)

## Quick Start

1. **Access Calibre-Web**: Open your browser and navigate to:
   ```
   http://localhost:8083
   ```
   or for the OPDS catalog:
   ```
   http://localhost:8083/opds
   ```
2. **Log in**: Use the default admin credentials:
   - **Username:** admin
   - **Password:** admin123
3. **Database Setup**: If you do not have a Calibre database, download a sample from:
   ```
   https://github.com/janeczku/calibre-web/raw/master/library/metadata.db
   ```
   Move it out of the Calibre-Web folder to avoid overwriting during updates.
4. **Configure Calibre Database**: In the admin interface, set the `Location of Calibre database` to the path of the folder containing your Calibre library (where `metadata.db` is located) and click "Save".
5. **Google Drive Integration**: For hosting your Calibre library on Google Drive, refer to the [Google Drive integration guide](https://github.com/janeczku/calibre-web/wiki/G-Drive-Setup#using-google-drive-integration).
6. **Admin Configuration**: Configure your instance via the admin page, referring to the [Basic Configuration](https://github.com/janeczku/calibre-web/wiki/Configuration#basic-configuration) and [UI Configuration](https://github.com/janeczku/calibre-web/wiki/Configuration#ui-configuration) guides.

## Requirements

- **Python Version**: Ensure you have Python 3.7 or newer.
- **Imagemagick**: Required for cover extraction from EPUBs. Windows users may also need to install [Ghostscript](https://ghostscript.com/releases/gsdnld.html) for PDF cover extraction.
- **Optional Tools**:
   - **Calibre desktop program**: Recommended for on-the-fly conversion and metadata editing. Set the path to Calibre’s converter tool on the setup page.
   - **Kepubify tool**: Needed for Kobo device support. Download the tool and place the binary in `/opt/kepubify` on Linux or `C:\Program Files\kepubify` on Windows.

## Docker Images

Pre-built Docker images are available:

### **LinuxServer - x64, aarch64**
- **Docker Hub**: [linuxserver/calibre-web](https://hub.docker.com/r/linuxserver/calibre-web)
- **GitHub**: [linuxserver/docker-calibre-web](https://github.com/linuxserver/docker-calibre-web)
- **Optional Calibre layer**: [linuxserver/docker-mods](https://github.com/linuxserver/docker-mods/tree/universal-calibre)

To include the Calibre `ebook-convert` binary (x64 only), add the environment variable:
``` 
DOCKER_MODS=linuxserver/mods:universal-calibre
```
in your Docker run/compose file. Omit this variable for a lightweight image.

- **Paths Configuration**:
   - Set **Path to Calibre Binaries** to `/usr/bin`.
   - Set **Path to Unrar** to `/usr/bin/unrar`.

## Troubleshooting

- **Common Issues**: 
   - If you experience issues starting the application, check the log files located in the `logs` directory for error messages.
   - If eBooks fail to load, verify that the `Location of Calibre database` is correctly set and that the database file is accessible.
   - You need to enable uploads under `Basic settings` for this option to appear

- **Configuration Errors**: Ensure that your Calibre database is compatible and properly formatted. Refer to the Calibre documentation for guidance on maintaining the database.

- **Performance Problems**: 
   - If the application is slow, consider increasing the allocated resources (CPU/RAM) to your server or optimizing the Calibre database by removing duplicates and unnecessary entries.
   - Regularly clear the cache in your web browser to improve loading times.

- **User Management Issues**: If users are unable to log in or register, check the user permission settings in the admin interface. Ensure that registration is enabled and that users are being assigned appropriate roles.

- **Support Resources**: For additional help, consider visiting the [FAQ section](https://github.com/janeczku/calibre-web/wiki/FAQ) of the wiki or posting your questions in the [Discord community](https://discord.gg/h2VsJ2NEfB).

## Contributor Recognition

We would like to thank all the [contributors](https://github.com/janeczku/calibre-web/graphs/contributors) and maintainers of Calibre-Web for their valuable input and dedication to the project. Your contributions are greatly appreciated.

## Contact

Join us on [Discord](https://discord.gg/h2VsJ2NEfB)

For more information, How To's, and FAQs, please visit the [Wiki](https://github.com/janeczku/calibre-web/wiki)

## Contributing to Calibre-Web

To contribute, please check our [Contributing Guidelines](https://github.com/janeczku/calibre-web/blob/master/CONTRIBUTING.md). We welcome issues, feature requests, and pull requests from the community.

### Reporting Bugs

If you encounter bugs or issues, please report them in the [issues section](https://github.com/janeczku/calibre-web/issues) of the repository. Be sure to include detailed information about your setup and the problem encountered.

### Feature Requests

We welcome suggestions for new features. Please create a new issue in the repository to discuss your ideas.

## Additional Resources

- **Documentation**: Comprehensive documentation is available on the [Calibre-Web wiki](https://github.com/janeczku/calibre-web/wiki).
- **Community Contributions**: Explore the [community contributions](https://github.com/janeczku/calibre-web/pulls) to see ongoing work and how you can get involved.

---

Thank you for using Calibre-Web! We hope you enjoy managing your eBook library with our tool.
