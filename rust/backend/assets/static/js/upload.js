// Header Upload button: one request per file, a progress bar for each, and a failed file does not stop the others.
// Shared by the Flask layout (plain_layout.html) and the Rust pages (auth_page::layout*); the labels and the CSRF token
// come from data-* attributes on #plain-upload-panel, so there is one copy of this logic.
(() => {
  const input = document.getElementById('plain-upload');
  const panel = document.getElementById('plain-upload-panel');
  if (!input || !panel) return;
  const list = document.getElementById('plain-upload-list');
  const summary = document.getElementById('plain-upload-summary');
  const close = document.getElementById('plain-upload-close');
  const text = panel.dataset;
  const size = n => n >= 1048576 ? (n / 1048576).toFixed(1) + ' MB' : Math.max(1, Math.round(n / 1024)) + ' KB';
  close.addEventListener('click', () => window.location.reload());

  const send = (file, row) => new Promise(resolve => {
    const bar = row.querySelector('progress'), state = row.querySelector('.state');
    const data = new FormData();
    data.append('csrf_token', text.token);
    data.append('btn-upload', file, file.name);
    const xhr = new XMLHttpRequest();
    xhr.open('POST', text.url);
    xhr.setRequestHeader('X-CSRFToken', text.token);
    xhr.responseType = 'json';
    xhr.withCredentials = true;
    xhr.upload.addEventListener('progress', event => {
      if (!event.lengthComputable) return;
      bar.max = event.total; bar.value = event.loaded;
      state.textContent = Math.round(100 * event.loaded / event.total) + '%';
    });
    // All bytes are sent; the server still reads the metadata and writes the book.
    xhr.upload.addEventListener('load', () => { bar.removeAttribute('value'); state.textContent = text.processing; });
    const fail = message => {
      row.classList.add('plain-upload-failed'); bar.hidden = true;
      state.textContent = message || text.failed; resolve(null);
    };
    xhr.addEventListener('error', () => fail(text.failed));
    xhr.addEventListener('abort', () => fail(text.failed));
    xhr.addEventListener('load', () => {
      const body = xhr.response;
      const result = body && body.results && body.results[0];
      if (xhr.status !== 200 || !result) { fail((body && body.error) || text.failed + ' (' + xhr.status + ')'); return; }
      if (!result.ok) { fail(result.error); return; }
      bar.hidden = true; row.classList.add('plain-upload-ok');
      state.textContent = '';
      const link = document.createElement('a');
      link.href = result.url + '/'; link.textContent = result.title;
      state.append(text.done + ': ', link);
      resolve({ location: body.location, result });
    });
    xhr.send(data);
  });

  input.addEventListener('change', async () => {
    const files = [...input.files];
    if (!files.length) return;
    input.disabled = true;
    list.replaceChildren(); close.hidden = true; summary.textContent = '';
    const rows = files.map(file => {
      const row = document.createElement('li');
      const name = document.createElement('span');
      name.className = 'name'; name.textContent = file.name + ' (' + size(file.size) + ')';
      const bar = document.createElement('progress');
      bar.max = 1; bar.value = 0; bar.setAttribute('aria-label', file.name);
      const state = document.createElement('span');
      state.className = 'state'; state.textContent = text.waiting;
      row.append(name, bar, state); list.append(row);
      return row;
    });
    panel.hidden = false;
    let ok = 0, last = null;
    for (let i = 0; i < files.length; i++) {
      summary.textContent = (i + 1) + ' ' + text.of + ' ' + files.length;
      const outcome = await send(files[i], rows[i]);
      if (outcome) { ok++; last = outcome; }
    }
    input.value = ''; input.disabled = false;
    summary.textContent = ok + ' ' + text.of + ' ' + files.length + ' ' + text.uploaded;
    // One file that worked: go straight to the book, as before. Anything else stays visible so no error is missed.
    if (files.length === 1 && ok === 1) { window.location.assign(last.location); return; }
    close.hidden = false; close.focus();
  });
})();
