(() => {
  const token = document.querySelector('input[name="csrf_token"]').value;
  for (const button of document.querySelectorAll('button[data-job]')) {
    button.onclick = async () => {
      if (!confirm(`${button.textContent}?`)) return;
      const output = button.parentElement.querySelector('output');
      button.disabled = true;
      output.value = 'Submitting…';
      try {
        const response = await fetch(button.dataset.job, {
          method: 'POST', redirect: 'error', headers: { 'X-CSRFToken': token },
        });
        // The metadata backup returns JSON as text, unlike the other job handlers.
        const result = await response.json();
        output.value = result.message || result.text || (response.ok && result.success !== false ? 'Queued' : `Request failed (${response.status})`);
      } catch {
        output.value = 'Request failed. Check Tasks or sign in again.';
      } finally {
        button.disabled = false;
      }
    };
  }
})();
