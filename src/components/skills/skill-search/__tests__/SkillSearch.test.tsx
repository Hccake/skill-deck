/* @vitest-environment jsdom */

import '@/test-utils';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { searchDiscoverSkills } from '@/lib/discover/api';
import { SkillSearch } from '../SkillSearch';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

vi.mock('@/lib/discover/api', () => ({
  searchDiscoverSkills: vi.fn(),
}));

const searchMock = vi.mocked(searchDiscoverSkills);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function searchResponse(name: string) {
  return [{
    slug: name,
    name,
    installs: 1,
    source: `owner/${name}`,
    displayMetric: {
      kind: 'installs' as const,
      rawText: '1',
      sortValue: 1,
    },
    isOfficial: false,
    detailUrl: `https://skills.sh/owner/${name}/${name}`,
  }];
}

async function flushAsyncWork() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe('SkillSearch', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    searchMock.mockReset();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('ignores stale results when an earlier search resolves after a newer query', async () => {
    const firstSearch = deferred<ReturnType<typeof searchResponse>>();
    const secondSearch = deferred<ReturnType<typeof searchResponse>>();

    searchMock
      .mockReturnValueOnce(firstSearch.promise)
      .mockReturnValueOnce(secondSearch.promise);

    render(<SkillSearch onInstall={vi.fn()} />);

    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'ab' } });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });

    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'abc' } });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });

    await act(async () => {
      secondSearch.resolve(searchResponse('new-result'));
    });
    await flushAsyncWork();

    expect(screen.getByText('new-result')).toBeTruthy();

    await act(async () => {
      firstSearch.resolve(searchResponse('old-result'));
    });
    await flushAsyncWork();

    expect(screen.queryByText('old-result')).toBeNull();
    expect(screen.getByText('new-result')).toBeTruthy();
  });

  it('不同仓库的同名结果在换词后一起移除，点击只选择新来源', async () => {
    const onInstall = vi.fn();
    searchMock.mockResolvedValueOnce(['first', 'second'].map(owner => ({
      ...searchResponse('demo')[0],
      source: `${owner}/repo`,
      detailUrl: `https://skills.sh/${owner}/repo/demo`,
    }))).mockResolvedValueOnce(searchResponse('typescript'));
    render(<SkillSearch onInstall={onInstall} />);

    const search = async (value: string) => {
      fireEvent.change(screen.getByRole('searchbox'), { target: { value } });
      await act(async () => { await vi.advanceTimersByTimeAsync(300); });
    };
    await search('demo');
    expect(screen.getAllByText('demo')).toHaveLength(2);
    await search('typescript');
    expect(screen.queryByText('demo')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'skills.discover.install' }));
    expect(onInstall).toHaveBeenCalledWith(expect.objectContaining({ source: 'owner/typescript' }));
  });

  it('输入新关键词后立即收起旧操作，失败重试仍使用新关键词', async () => {
    searchMock.mockResolvedValueOnce(searchResponse('demo'))
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValueOnce(searchResponse('typescript'));
    render(<SkillSearch onInstall={vi.fn()} />);
    const input = screen.getByRole('searchbox');
    fireEvent.change(input, { target: { value: 'demo' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(300); });
    expect(screen.getByText('demo')).toBeTruthy();

    fireEvent.change(input, { target: { value: 'typescript' } });
    expect(screen.queryByRole('button', { name: 'skills.discover.install' })).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(300); });
    fireEvent.click(screen.getByRole('button', { name: 'skills.discover.retry' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(300); });
    expect(searchMock).toHaveBeenLastCalledWith('typescript');
    expect(screen.getByText('typescript')).toBeTruthy();
  });

  it('uses the caller action label when a search result selects a source', async () => {
    const onInstall = vi.fn();
    searchMock.mockResolvedValue(searchResponse('library-result'));

    render(
      <SkillSearch
        onInstall={onInstall}
        actionLabel="Use source"
      />,
    );

    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'library' } });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });
    await flushAsyncWork();

    fireEvent.click(screen.getByRole('button', { name: 'Use source' }));
    expect(onInstall).toHaveBeenCalledWith(expect.objectContaining({ name: 'library-result' }));
  });
});
