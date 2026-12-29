import assert from 'node:assert/strict';
import { browser, $ } from '@wdio/globals';

// 真实联网检查只依赖榜单和详情的读取结果，具体排序、字段及正文长度可以改变。
describe('Discover online', () => {
  it('loads the live leaderboard and opens a detail through Tauri', async function () {
    this.timeout(90000);
    await $('header nav a[href="/discover"]').waitForDisplayed();
    await $('header nav a[href="/discover"]').click();
    const list = '#discover-list-fixed';
    const item = $(list + ' [data-skill-open]');
    await $(list + ' [aria-busy="false"]').waitForExist({ timeout: 36000 });
    const listError = await browser.execute(() =>
      document.querySelector('#discover-list-fixed [role="alert"]')?.textContent ?? null);
    assert.equal(listError, null, '排行榜请求失败，请查看本次运行的应用日志');
    assert.ok(await item.isDisplayed(), '排行榜未解析出可打开的 Skill');
    const key = await item.getAttribute('data-skill-item');
    assert.ok(key && !key.includes('/fixture/demo/'), '联网检查需要重新构建启用真实请求的桌面应用');
    await item.click();
    const detail = '#discover-detail-fixed';
    await $(detail + ' .discover-detail-content[aria-busy="false"]').waitForExist({ timeout: 36000 });
    assert.ok(await $(detail + ' .discover-reading').isDisplayed(), '已打开榜单项，但未能读取详情');
    assert.ok((await $(detail + ' h2').getText()).trim());
  });
});
