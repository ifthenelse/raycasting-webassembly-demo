const assert = require('assert');
const puppeteer = require('puppeteer');

const url = 'http://localhost:3000/index.html';
const sleep = (ms) => new Promise((res) => setTimeout(res, ms));

(async () => {
  const browser = await puppeteer.launch({ args: ['--no-sandbox', '--disable-setuid-sandbox'] });
  const failures = [];
  async function check(name, viewport, fn) {
    const page = await browser.newPage();
    try {
      await page.setViewport(viewport);
      await page.goto(url, { waitUntil: 'networkidle2' });
      await page.waitForFunction(() => document.activeElement?.id === 'screen');
      await fn(page);
      console.log(`ok   ${name}`);
    } catch (e) {
      failures.push(name);
      console.error(`FAIL ${name}: ${e.message}`);
    }
    await page.close();
  }

  // The map as printMap() logs it, without the player line.
  const readMap = (page) =>
    page.evaluate(() => {
      const lines = [];
      const log = console.log;
      console.log = (s) => lines.push(s);
      window.printMap();
      console.log = log;
      return lines[lines.length - 1];
    });
  const boxOf = (page) => page.$eval('#screen', (c) => ({ w: c.clientWidth, h: c.clientHeight }));
  const angle = (page) =>
    page.evaluate(() => Math.atan2(window.wasm.get_dir_y(), window.wasm.get_dir_x()));
  // Distance moved per radian turned, so the result does not depend on frame timing.
  const speedPerRadian = (page) =>
    page.evaluate(
      () =>
        new Promise((resolve) => {
          const w = window.wasm;
          const read = () => [w.get_pos_x(), w.get_pos_y(), w.get_dir_x(), w.get_dir_y()];
          let before = null;
          const tick = () => {
            const now = read();
            if (before) {
              const turned = Math.acos(Math.min(1, before[2] * now[2] + before[3] * now[3]));
              if (turned > 0.005) {
                resolve(Math.hypot(now[0] - before[0], now[1] - before[1]) / turned);
                return;
              }
            }
            before = now;
            requestAnimationFrame(tick);
          };
          requestAnimationFrame(tick);
        })
    );

  const desktop = { width: 1400, height: 900 };

  await check('every load and every M press gives a new map', desktop, async (page) => {
    const first = await readMap(page);
    await page.keyboard.press('KeyM');
    const second = await readMap(page);
    assert.notStrictEqual(second, first, 'M kept the same map');
    await page.reload({ waitUntil: 'networkidle2' });
    assert.notStrictEqual(await readMap(page), first, 'reload kept the same map');
  });

  await check('the seed in the panel rebuilds the map on screen', desktop, async (page) => {
    for (const step of ['load', 'M']) {
      if (step === 'M') await page.keyboard.press('KeyM');
      const map = await readMap(page);
      await page.click('button[title="Regenerate using seed"]');
      assert.strictEqual(await readMap(page), map, `after ${step}`);
      await page.focus('#screen');
    }
  });

  await check('arrow keys do not scroll the page', desktop, async (page) => {
    for (const key of ['ArrowDown', 'ArrowDown', 'ArrowDown']) await page.keyboard.press(key);
    await sleep(200);
    assert.strictEqual(await page.evaluate(() => window.scrollY), 0);
  });

  await check(
    'a held key keeps working after the opposite key is tapped',
    desktop,
    async (page) => {
      await page.keyboard.down('ArrowLeft');
      await page.keyboard.press('ArrowRight');
      await sleep(50);
      const before = await angle(page);
      await sleep(200);
      assert.notStrictEqual(await angle(page), before, 'player stopped turning');
    }
  );

  await check('walking ends when the game loses focus', desktop, async (page) => {
    await page.keyboard.down('ShiftLeft');
    await page.evaluate(() => document.activeElement.blur());
    await page.keyboard.up('ShiftLeft');
    await page.focus('#screen');
    await page.keyboard.down('ArrowLeft');
    await page.keyboard.down('ArrowUp');
    const speed = await speedPerRadian(page);
    assert.ok(speed > 1, `moves ${speed.toFixed(2)} per radian, expected about 1.25`);
  });

  for (const viewport of [desktop, { width: 1000, height: 800 }, { width: 390, height: 844 }]) {
    await check(`the game view fits a ${viewport.width}px window`, viewport, async (page) => {
      const { w, h } = await boxOf(page);
      assert.ok(Math.abs(w / h - 1.6) < 0.02, `stretched: ${w}x${h}`);
      const clipped = await page.evaluate(() =>
        ['#screen', '#sidebar', '#mapOverlay'].filter((id) => {
          const r = document.querySelector(id).getBoundingClientRect();
          return r.left < 0 || r.right > window.innerWidth;
        })
      );
      assert.deepStrictEqual(clipped, [], 'runs off the side of the window');
      assert.ok(w >= Math.min(viewport.width * 0.4, 960), `too small: ${w}x${h}`);
    });
  }

  await check('the minimap survives closing and opening the panel', desktop, async (page) => {
    const size = () => page.$eval('#mapOverlay', (c) => [c.width, c.height].join('x'));
    const before = await size();
    await page.click('button[title="Hide panel"]');
    await page.click('#openSidebar');
    await sleep(100);
    assert.strictEqual(await size(), before);
  });

  await browser.close();
  if (failures.length) process.exit(1);
  console.log('✅ done 004-controls_and_layout');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
