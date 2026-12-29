// 仅替换桌面回归的网络响应，保留真实的 HTML 解析、缓存和渲染流程。
export async function getDiscoverLeaderboardTransport() {
  const leaderboardHtml = ['alpha', 'beta'].map((name, index) => `
    <a href="/fixture/demo/${name}">
      <span>${index + 1}</span><div><h3>${name}</h3><p>fixture/demo</p></div>
      <div><span>${100 - index}</span></div>
    </a>
  `).join('');
  return { leaderboardHtml, officialCreators: [] };
}

export async function searchDiscoverSkillsTransport() {
  return { searchJson: '{"skills":[]}', officialCreators: [] };
}

export async function getDiscoverSkillDetailTransport(_source, name) {
  const paragraphs = Array.from({ length: 40 }, (_, index) =>
    `<p>Step ${index + 1}. Use the arrow keys to move between items while reading the current Skill.</p>`,
  );
  return `<h1>${name}</h1>
    <div><span>Risk</span><span>low</span></div>
    <div><span>GitHub Stars</span><span>22</span></div>
    <article>${paragraphs.join('')}</article>`;
}
