import { afterEach, describe, expect, it, vi } from 'vitest';
import { isPublished } from '../scripts/check-published.mjs';

describe('release registry checks', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('only treats HTTP 404 as an unpublished version', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 404 })));
    await expect(isPublished('@cadre-dev/framework', '0.4.0')).resolves.toBe(false);
  });

  it('recognizes the exact published package and version', async () => {
    const fetchMock = vi.fn().mockResolvedValue(Response.json({
      name: '@cadre-dev/framework',
      version: '0.4.0',
    }));
    vi.stubGlobal('fetch', fetchMock);
    await expect(isPublished('@cadre-dev/framework', '0.4.0')).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      'https://registry.npmjs.org/%40cadre-dev%2Fframework/0.4.0',
      expect.objectContaining({ signal: expect.any(AbortSignal) }),
    );
  });

  it('fails explicitly on registry outages and unexpected metadata', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 503 })));
    await expect(isPublished('@cadre-dev/framework', '0.4.0')).rejects.toThrow('HTTP 503');
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json({ version: '0.3.1' })));
    await expect(isPublished('@cadre-dev/framework', '0.4.0')).rejects.toThrow('Unexpected npm registry metadata');
  });
});
