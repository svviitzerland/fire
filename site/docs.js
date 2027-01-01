// Copy buttons, and the match of the chapter that you read.
{
  for (const box of document.querySelectorAll('.code')) {
    const button = document.createElement('button');
    button.type = 'button'; button.textContent = 'Copy';
    button.addEventListener('click', async () => {
      // only what you type: no prompts, no answers
      const pre = box.querySelector('pre');
      const typed = [...pre.querySelectorAll('b')].map(line => line.textContent).join('\n');
      try { await navigator.clipboard.writeText(typed || pre.textContent.trim()); } catch { return; }
      button.textContent = 'Copied'; setTimeout(() => { button.textContent = 'Copy'; }, 1500);
    });
    box.append(button);
  }
  const links = [...document.querySelectorAll('.list a')];
  const parts = links.map(link => document.querySelector(link.getAttribute('href')));
  let now = -1;
  const look = () => {
    const end = scrollY + innerHeight >= document.documentElement.scrollHeight - 4;
    const at = end ? parts.length - 1 : parts.findLastIndex(part => part.getBoundingClientRect().top < innerHeight * 0.3);
    if (at === now) return;
    now = at;
    links.forEach((link, i) => { link.classList.toggle('read', i < at); if (i === at) link.setAttribute('aria-current', 'true'); else link.removeAttribute('aria-current'); });
  };
  addEventListener('scroll', look, { passive: true }); addEventListener('resize', look); look();
}
