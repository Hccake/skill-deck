import assert from 'node:assert/strict';
import path from 'node:path';
import { browser, $ } from '@wdio/globals';
import { focusMainWindow, invoke, viewport } from './desktop-window.mjs';

describe('Install wizard window', () => {
  it('keeps navigation and window controls separate when both status entries are visible', async () => {
    await $('header nav a[href="/settings"]').waitForDisplayed();
    await $('header nav a[href="/settings"]').click();
    await $('button=English').waitForDisplayed();
    await $('button=English').click();
    await $('header nav a[href="/"]').click();
    const main = await browser.getWindowHandle();
    await invoke('open_install_wizard', {
      entryPoint: 'skills-panel',
      context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
      projectPath: null, prefillSource: null, prefillSkillName: null,
    });
    await browser.waitUntil(async () => (await browser.getWindowHandles()).length === 2);
    const handles = await browser.getWindowHandles();
    await browser.switchToWindow(main);
    await viewport(720, 520);
    await $('header button[aria-label="View issues requiring attention"]').waitForDisplayed();
    await $('header button[aria-label="Changes temporarily unavailable"]').waitForDisplayed();
    const overlap = await browser.execute(() => {
      const controls = [...document.querySelectorAll('header nav a,header button')]
        .filter(el => el.getClientRects().length).map(el => el.getBoundingClientRect());
      return controls.some((a, i) => controls.slice(i + 1).some(b => (
        Math.min(a.right, b.right) - Math.max(a.left, b.left) > 1
        && Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top) > 1
      )));
    });
    assert.equal(overlap, false);
    await browser.saveScreenshot(path.join(process.env.SKILL_DECK_E2E_OUTPUT, 'workspace-header-status-720.png'));
    await browser.switchToWindow(handles.find(handle => handle !== main));
    await $('button=Cancel').waitForDisplayed();
    await $('button=Cancel').click();
    await browser.waitUntil(async () => (await browser.getWindowHandles()).length === 1);
    await browser.switchToWindow(main);
    await $('header nav a[href="/"]').waitForDisplayed();
    await focusMainWindow();
  });
});
