// Copy buttons, and the match that burns down as you read.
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
  const list = document.querySelector('.list details'), stick = list.querySelector('.stick');
  const links = [...list.querySelectorAll('a')];
  const parts = links.map(link => document.querySelector(link.getAttribute('href')));
  const small = matchMedia('(max-width: 820px)');
  const fold = () => { list.open = !small.matches; };
  fold(); small.addEventListener('change', fold);
  list.addEventListener('click', event => { if (small.matches && event.target.closest('a')) list.open = false; });
  let now = -1;
  const look = () => {
    const end = scrollY + innerHeight >= document.documentElement.scrollHeight - 4;
    const at = Math.max(0, end ? parts.length - 1 : parts.findLastIndex(part => part.getBoundingClientRect().top < innerHeight * 0.3));
    if (at === now) return;
    now = at;
    links.forEach((link, i) => { if (i === at) link.setAttribute('aria-current', 'true'); else link.removeAttribute('aria-current'); });
    if (small.matches) { list.querySelector('summary').textContent = links[at].textContent; return; }
    stick.style.setProperty('--at', `${links[at].offsetTop + links[at].offsetHeight / 2}px`);
    const box = list.parentElement; // keeps the flame in sight if the window is low
    if (box.scrollHeight > box.clientHeight) box.scrollTo({ top: links[at].offsetTop - box.clientHeight / 2 });
  };
  addEventListener('scroll', look, { passive: true }); addEventListener('resize', () => { now = -1; look(); }); look();
}
