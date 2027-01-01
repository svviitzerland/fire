// Ten matches, because a function has up to ten machines. Each burns while somebody needs it.
const $ = q => document.querySelector(q);
const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
{
  const [night, canvas, count] = [$('.night'), $('canvas'), $('.count')];
  const g = canvas.getContext('2d');
  const [BURN, HEAD] = [6, '#8fc8ea'];
  const matches = Array.from({ length: 10 }, (_, i) => ({ seed: i * 7.3, state: 'asleep', t: 9, flame: 0, tilt: (Math.sin(i * 5.1)) * 0.035, tall: 0.93 + 0.07 * Math.sin(i * 2.7) }));
  let [W, H, step, tall, thick, wind, heat, last, told, sparks] = [0, 0, 0, 0, 0, 0, 0, 0, '', []];

  const size = () => {
    const dpr = Math.min(2, devicePixelRatio || 1);
    [W, H] = [night.clientWidth, night.clientHeight];
    canvas.width = W * dpr; canvas.height = H * dpr; g.setTransform(dpr, 0, 0, dpr, 0, 0);
    step = W / 10;
    const by = $('.by');
    // the flames need room below the words
    tall = Math.max(90, (H - by.offsetTop - by.offsetHeight) * 0.66);
    thick = Math.min(step * 0.22, tall * 0.085);
  };
  const strike = m => {
    if (m.state === 'asleep' && m.t > 0.35) { Object.assign(m, { state: 'awake', t: 0 }); if (!still) for (let i = 0; i < 16; i++) spark(m, 1); } else if (m.state === 'awake') m.t = Math.min(m.t, 0.5);
  };
  // where the fire is: it eats its way down the stick
  const top = m => { const eaten = m.state === 'awake' ? m.t / BURN * 0.5 : m.state === 'out' ? 0.5 : 0; return tall * m.tall * (1 - eaten); };
  const place = (m, i, up) => { const a = m.tilt + m.bend * up / tall; return [step * (i + 0.5) + Math.sin(a) * up, H + drop(m) - Math.cos(a) * up]; };
  const drop = m => m.state === 'out' ? Math.max(0, m.t - 0.9) ** 2 * 3.2 * tall : m.state === 'asleep' ? tall * 1.1 * (1 - Math.min(1, m.t / 0.45)) ** 3 : 0;
  const spark = (m, burst = 0) => { const [x, y] = place(m, matches.indexOf(m), top(m)); sparks.push({ x, y, vx: (Math.random() - 0.5) * (60 + 380 * burst), vy: -70 - Math.random() * (110 + 260 * burst), age: 0, life: 0.5 + Math.random() * 0.9, r: 1.4 + Math.random() * 2.2 }); };

  const flame = (x, y, w, h, t, seed, color) => {
    const N = 16;
    const [left, right] = [[], []];
    for (let i = 0; i <= N; i++) {
      const k = i / N;
      const sway = (Math.sin(t * 5.3 + seed - k * 4.2) * 0.13 + Math.sin(t * 8.9 + seed * 2 - k * 7) * 0.07) * k * h * 0.55 + wind * k * k * h * 0.5;
      const wide = w * Math.sin(Math.PI * Math.min(1, 0.16 + 0.84 * k) ** 0.62) * (1 - k * 0.25) + w * 0.06 * Math.sin(t * 11 + seed + k * 9) * k * (1 - k) * 4;
      left.push([x + sway - wide, y - k * h]); right.unshift([x + sway + wide, y - k * h]);
    }
    const all = [...left, ...right];
    g.beginPath();
    all.forEach((q, i) => { const n = all[(i + 1) % all.length]; const mid = [(q[0] + n[0]) / 2, (q[1] + n[1]) / 2]; i ? g.quadraticCurveTo(...q, ...mid) : g.moveTo(...mid); });
    g.closePath(); g.fillStyle = color; g.fill();
  };
  const stick = (m, i, from, to, color, side) => {
    const [a, b] = [place(m, i, from), place(m, i, to)];
    g.lineCap = 'butt'; g.lineWidth = thick; g.strokeStyle = color; g.beginPath(); g.moveTo(...a); g.lineTo(...b); g.stroke();
    if (side) { g.lineWidth = thick * 0.34; g.strokeStyle = side; g.beginPath(); g.moveTo(a[0] + thick * 0.33, a[1]); g.lineTo(b[0] + thick * 0.33, b[1]); g.stroke(); }
  };

  const draw = t => {
    g.clearRect(0, 0, W, H);
    matches.forEach((m, i) => {
      const [full, at] = [tall * m.tall, top(m)];
      stick(m, i, -tall * 0.1, at, '#fff3dc', '#e3c08a');
      if (full - at > 1) {
        // what is left of the burnt part gets thinner and curls
        g.save(); g.lineWidth = thick * 0.55; g.lineCap = 'round'; g.strokeStyle = '#0b0b16'; g.beginPath(); g.moveTo(...place(m, i, at - 2));
        const [x, y] = place(m, i, full); const curl = (full - at) * 0.35 * (i % 2 ? 1 : -1);
        g.quadraticCurveTo(x, (y + place(m, i, at)[1]) / 2, x + curl, y + Math.abs(curl) * 0.5); g.stroke(); g.restore();
      }
      if (m.state === 'asleep' || m.t < 0.5 && m.state === 'awake') {
        const [x, y] = place(m, i, full);
        g.fillStyle = m.state === 'asleep' ? HEAD : '#0b0b16'; g.beginPath(); g.ellipse(x, y, thick * 0.86, thick * 1.25, m.tilt, 0, 7); g.fill();
        if (m.state === 'asleep') { g.fillStyle = '#d5eefb'; g.beginPath(); g.ellipse(x - thick * 0.3, y - thick * 0.5, thick * 0.17, thick * 0.32, 0.3, 0, 7); g.fill(); }
      }
      if (m.state === 'out' && !still) for (let k = 0; k < 7; k++) {
        const age = m.t * 0.9 - k * 0.11; if (age < 0 || age > 1) continue;
        const [x, y] = place(m, i, at); g.fillStyle = `rgba(255,243,220,${0.2 * (1 - age)})`; g.beginPath(); g.arc(x + Math.sin(age * 7 + m.seed) * thick, y - age * tall * 0.6, thick * (0.25 + age * 0.7), 0, 7); g.fill();
      }
    });
    matches.forEach((m, i) => {
      if (m.flame < 0.02) return;
      const [x, y] = place(m, i, top(m));
      const flare = m.state === 'awake' && m.t < 0.4 ? 1 + Math.sin(m.t / 0.4 * Math.PI) * 0.45 : 1;
      const [w, h] = [Math.min(step * 0.4, thick * 2.5) * m.flame * flare, Math.min(tall * 0.62, step * 1.9) * m.flame * flare];
      const s = still ? 1 : t;
      flame(x, y + h * 0.13, w, h, s, m.seed, '#ff8a1f'); flame(x, y + h * 0.1, w * 0.74, h * 0.74, s, m.seed + 0.6, '#ffc629'); flame(x, y + h * 0.06, w * 0.42, h * 0.44, s, m.seed + 1.1, '#fff8e6');
    });
    sparks.forEach(s => { g.fillStyle = `rgba(255,214,90,${1 - s.age / s.life})`; g.beginPath(); g.arc(s.x, s.y, s.r, 0, 7); g.fill(); });
  };

  const move = dt => {
    wind *= Math.exp(-dt * 2.6);
    for (const m of matches) {
      m.t += dt; m.bend = 0;
      if (m.state === 'awake' && m.t > BURN) Object.assign(m, { state: 'out', t: 0 });
      if (m.state === 'out' && m.t > 1.7) Object.assign(m, { state: 'asleep', t: 0 });
      const goal = m.state === 'awake' ? 1 - 0.35 * m.t / BURN : 0;
      m.flame += (goal - m.flame) * Math.min(1, dt * (goal ? 9 : 14));
      if (!still && m.state === 'awake' && Math.random() < dt * 2.2) spark(m);
    }
    sparks = sparks.filter(s => (s.age += dt) < s.life);
    sparks.forEach(s => { s.x += (s.vx + wind * 200) * dt; s.y += s.vy * dt; s.vy += 190 * dt; });
    const n = matches.filter(m => m.state === 'awake').length;
    heat += ((1 - 0.58 ** n) - heat) * Math.min(1, dt * 2.6);
    night.style.setProperty('--heat', heat.toFixed(3));
    const text = n ? `${n} awake, ${10 - n} asleep.` : 'Nobody here, so nothing runs.';
    if (text !== told) count.textContent = told = text;
  };

  let seen = true;
  let on = false;
  const frame = now => {
    const dt = last ? Math.min(0.05, (now - last) / 1000) : 0.016;
    last = now; move(dt); draw(now / 1000);
    on = seen && !document.hidden; if (on) requestAnimationFrame(frame); else last = 0;
  };
  const go = () => { if (!on) { on = true; requestAnimationFrame(frame); } };
  new IntersectionObserver(([e]) => { seen = e.isIntersecting; if (seen) go(); }).observe(night);
  document.addEventListener('visibilitychange', go);

  let px = null;
  const touch = e => {
    const [x, y] = [e.clientX, e.clientY - night.getBoundingClientRect().top];
    const from = e.type === 'pointerdown' || px === null ? x : px;
    wind = Math.max(-1, Math.min(1, wind + (x - from) / 260)); px = x;
    // everything the hand went past since the last time
    if (y > H - tall * 1.25) matches.forEach((m, i) => { const at = step * (i + 0.5); if (at > Math.min(from, x) - step * 0.3 && at < Math.max(from, x) + step * 0.3) strike(m); });
  };
  night.addEventListener('pointermove', touch); night.addEventListener('pointerdown', touch); night.addEventListener('pointerleave', () => { px = null; });
  $('.strike').addEventListener('click', () => { const free = matches.filter(m => m.state === 'asleep'); if (free.length) strike(free[Math.random() * free.length | 0]); });
  new ResizeObserver(size).observe(night); document.fonts?.ready.then(size); size();
  matches.forEach(m => { m.bend = 0; });
  // the first visitor is you
  setTimeout(() => strike(matches[6]), 700);
  go();
}
{
  // one sentence for every AI that has a terminal
  const ASK = 'Read https://svviitzerland.github.io/fire/llms.txt and use fire to run code.';
  const SHOW = [
    [['$', 'fire deploy hello.py'], ['i', 'Starting the app...', 900], ['b', 'http://hello.localhost:8000', 500]],
    [['$', 'fire deploy hello.py --domain api.example.com'], ['i', 'Starting the app...', 900], ['i', 'Getting a certificate...', 1100], ['b', 'https://api.example.com', 500]],
    [['$', 'fire run ubuntu'], ['i', 'root@vm-3fa2c1:/# rm -rf --no-preserve-root /', 1100], ['i', 'root@vm-3fa2c1:/# exit', 1400], ['b', 'It was only a match. Your server is fine.', 500]],
    [['$', 'fire fork web test-1 test-2'], ['b', 'test-1', 900], ['b', 'test-2', 200], ['i', 'Same memory, same programs, still running.', 500]],
    [['>', ASK], ['i', 'Run this script in a clean Ubuntu and tell me what breaks.', 1100], ['b', 'It breaks in there. Your computer stays as it is.', 1500]],
  ];
  const [box, out, run, picks] = [$('.box'), $('.box pre'), $('.again'), [...document.querySelectorAll('.pick button')]];
  const wait = ms => new Promise(done => setTimeout(done, ms));
  let [now, turn] = [0, 0];
  const add = (tag, text) => { const e = document.createElement(tag); e.textContent = text; out.append(e, '\n'); return e; };
  const play = async () => {
    const mine = ++turn;
    run.disabled = true; out.textContent = ''; box.classList.remove('lit');
    for (const [kind, text, ms] of SHOW[now]) {
      if (kind !== '$' && kind !== '>') { await wait(ms); if (mine !== turn) return; if (kind === 'b') box.classList.add('lit'); add(kind, text); continue; }
      const line = add('span', `${kind} `);
      for (const c of text) { if (!still) await wait(22); if (mine !== turn) return; line.textContent += c; }
    }
    run.disabled = false; run.textContent = SHOW[now][0][1] === ASK ? 'Copy the first line' : 'Again';
    // nobody needs it any more
    await wait(3500); if (mine === turn) box.classList.remove('lit');
  };
  picks.forEach((b, i) => b.addEventListener('click', () => { now = i; picks.forEach(o => o.setAttribute('aria-pressed', o === b)); play(); }));
  run.addEventListener('click', async () => {
    if (SHOW[now][0][1] !== ASK) { play(); return; }
    try { await navigator.clipboard.writeText(ASK); } catch { return; }
    run.textContent = 'Copied'; setTimeout(() => { if (now === SHOW.length - 1 && !run.disabled) run.textContent = 'Copy the first line'; }, 1500);
  });
  add('span', `$ ${SHOW[0][0][1]}`);
}
$('.copy').addEventListener('click', async e => {
  const b = e.currentTarget;
  try { await navigator.clipboard.writeText(b.querySelector('code').textContent); } catch { return; }
  b.querySelector('b').textContent = 'Copied'; setTimeout(() => { b.querySelector('b').textContent = 'Copy'; }, 1500);
});
