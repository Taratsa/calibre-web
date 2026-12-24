(() => {
  const master = document.getElementById('select-all-proposals');
  if (!master) return;
  const boxes = () => Array.from(document.querySelectorAll('input[name="ids"][form="bulk-apply"]'));
  master.addEventListener('change', () => {
    for (const box of boxes()) box.checked = master.checked;
  });
  for (const box of boxes()) {
    box.addEventListener('change', () => {
      master.checked = boxes().every((b) => b.checked);
    });
  }
})();
