const filter = document.getElementById('api-filter');
const status = document.getElementById('search-status');
const groups = [...document.querySelectorAll('[data-api-section]')].map(section => ({
  section,
  link: document.querySelector(`nav a[href="#${section.id}"]`),
  entries: [...section.querySelectorAll('[data-api-entry]')].map(row => ({
    row,
    text: row.textContent.toLowerCase()
  }))
}));
filter.addEventListener('input', () => {
  const query = filter.value.trim().toLowerCase();
  let matches = 0;
  for (const { section, link, entries } of groups) {
    let count = 0;
    for (const { row, text } of entries) {
      row.hidden = !text.includes(query);
      if (!row.hidden) count++;
      for (const detail of row.querySelectorAll('details')) {
        if (!query) {
          if (detail.dataset.beforeSearch !== undefined) {
            detail.open = detail.dataset.beforeSearch === 'open';
            delete detail.dataset.beforeSearch;
          }
        } else {
          detail.dataset.beforeSearch ??= detail.open ? 'open' : 'closed';
          detail.open = !row.hidden && detail.textContent.toLowerCase().includes(query);
        }
      }
    }
    section.hidden = link.hidden = Boolean(query) && count === 0;
    const details = section.querySelector('[data-unavailable]');
    if (details) details.open = Boolean(query) && count > 0;
    matches += count;
  }
  status.textContent = !query ? '' : matches ? `${matches} matching ${matches === 1 ? 'entry' : 'entries'}` : 'No matching entries. Try a function or type name.';
});

document.addEventListener('click', event => {
  const link = event.target.closest('a[href^="#fn-"]');
  if (link && document.getElementById(link.hash.slice(1))?.hidden) {
    filter.value = '';
    filter.dispatchEvent(new Event('input'));
  }
});
