(() => {
  const master = document.getElementById('select-all-proposals');
  if (!master) return;
  const boxes = Array.from(document.querySelectorAll('input[name="ids"][form="bulk-apply"]'));
  master.form.addEventListener('submit', (event) => {
    const question = event.submitter?.dataset.confirm;
    if (question && !window.confirm(question)) event.preventDefault();
  });
  const count = document.getElementById('bulk-selected-count');
  const update = () => {
    const all = boxes;
    const checked = all.filter((box) => box.checked).length;
    if (count) {
      const template = count.dataset.message || '{n}';
      count.textContent = checked > 0 ? template.replace('{n}', String(checked)) : '';
    }
    master.checked = all.length > 0 && checked === all.length;
    master.indeterminate = checked > 0 && checked < all.length;
  };
  master.addEventListener('change', () => {
    for (const box of boxes) box.checked = master.checked;
    update();
  });
  for (const box of boxes) box.addEventListener('change', update);
  update();
})();
