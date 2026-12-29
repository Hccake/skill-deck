import assert from 'node:assert/strict';
import { browser, $ } from '@wdio/globals';

export async function settle() {
  await browser.executeAsync(async done => {
    await document.fonts.ready;
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    await Promise.allSettled(document.getAnimations().filter(animation => animation.playState === 'running' && animation.effect?.getComputedTiming().iterations !== Infinity).map(animation => animation.finished));
    requestAnimationFrame(done);
  });
}

export async function viewport(width, height) {
  let requestedWidth = width;
  let requestedHeight = height;
  for (let attempt = 0; attempt < 3; attempt++) {
    await browser.setWindowRect(null, null, requestedWidth, requestedHeight);
    await settle();
    const actual = await browser.execute(() => ({ width: innerWidth, height: innerHeight }));
    await browser.execute(({ width, height, actual }) => {
      window.__desktopViewport = { requested: { width, height }, actual };
    }, { width, height, actual });
    if (actual.width === width && actual.height === height) return;
    requestedWidth += width - actual.width;
    requestedHeight += height - actual.height;
  }
  assert.deepEqual(await browser.execute(() => ({ width: innerWidth, height: innerHeight })), { width, height });
}

export async function invoke(command, args) {
  const result = await browser.executeAsync((command, args, done) => {
    window.__TAURI_INTERNALS__.invoke(command, args).then(value => done({ value }), error => done({ error }));
  }, command, args);
  assert.equal(result.error, undefined, `${command}: ${JSON.stringify(result.error)}`);
  return result.value;
}

// WebDriver 切换的是操作对象，系统焦点可能仍在别的窗口。
export async function focusMainWindow() {
  const hasFocus = () => browser.execute(() => document.hasFocus());
  if (await hasFocus()) return;
  await invoke('plugin:window|set_focus', { label: 'main' });
  await browser.waitUntil(hasFocus, {
    timeoutMsg: 'Main WebView did not receive keyboard focus from the desktop session',
  });
}

// refresh 返回时旧文档可能还在。等新文档的主导航挂载后，再执行依赖动画帧的测量。
export async function refreshMainWindow() {
  await browser.execute(() => { document.documentElement.dataset.reloading = 'true'; });
  await browser.refresh();
  await $('html:not([data-reloading]) header nav a[href="/"]').waitForDisplayed();
}
