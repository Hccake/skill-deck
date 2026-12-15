import {
  getDiscoverLeaderboardTransport,
  getDiscoverSkillDetailTransport,
  searchDiscoverSkillsTransport,
} from '@/hooks/useTauriApi';
import { extractPathParts, parseLeaderboardHtml, parseSearchResults, parseSkillDetail, toAbsoluteUrl, type DiscoverSkillDetail } from './parsing';
import type { DiscoverSkillSummary, DiscoverTab } from './types';

export { parseDetailHtml, parseOfficialOwners, parseLeaderboardHtml, type DiscoverSkillDetail } from './parsing';

const inflightRequests = new Map<string, Promise<unknown>>();
const leaderboardCache = new Map<string, DiscoverSkillSummary[]>();
const detailCache = new Map<string, DiscoverSkillDetail>();

export function __resetDiscoverApiState(): void {
  inflightRequests.clear();
  leaderboardCache.clear();
  detailCache.clear();
}

function dedupeRequest<T>(key: string, loader: () => Promise<T>): Promise<T> {
  const cached = inflightRequests.get(key) as Promise<T> | undefined;
  if (cached) return cached;

  const promise = loader().finally(() => {
    inflightRequests.delete(key);
  });

  inflightRequests.set(key, promise as Promise<unknown>);
  return promise;
}

async function loadLeaderboard(tab: DiscoverTab): Promise<DiscoverSkillSummary[]> {
  const cacheKey = `leaderboard:${tab}`;
  const cached = leaderboardCache.get(cacheKey);
  if (cached) return cached;

  return dedupeRequest(cacheKey, async () => {
    const payload = await getDiscoverLeaderboardTransport(tab);
    const officialCreators = new Set(payload.officialCreators ?? []);

    const results = parseLeaderboardHtml(payload.leaderboardHtml, tab, officialCreators);
    leaderboardCache.set(cacheKey, results);
    return results;
  });
}

export async function searchDiscoverSkills(query: string): Promise<DiscoverSkillSummary[]> {
  const payload = await searchDiscoverSkillsTransport(query);
  return parseSearchResults(payload.searchJson, payload.officialCreators ?? []);
}

export async function getDiscoverLeaderboard(tab: DiscoverTab): Promise<DiscoverSkillSummary[]> {
  return loadLeaderboard(tab);
}

export async function getDiscoverSkillDetail(pathOrSlug: string): Promise<DiscoverSkillDetail> {
  const detailUrl = toAbsoluteUrl(pathOrSlug);
  const cached = detailCache.get(detailUrl);
  if (cached) return cached;

  return dedupeRequest(`detail:${detailUrl}`, async () => {
    const parts = extractPathParts(pathOrSlug);
    const siteDetail = parts[0] === 'site' && parts.length >= 3;
    const source = siteDetail ? parts[1] : parts.slice(0, 2).join('/');
    const skill = parts.at(-1) ?? '';
    if (!source || !skill || (!siteDetail && parts.length < 3)) {
      throw new Error('Invalid Discover detail reference');
    }
    const html = await getDiscoverSkillDetailTransport(source, skill);
    const detail = parseSkillDetail(html, pathOrSlug);
    detailCache.set(detailUrl, detail);
    return detail;
  });
}
