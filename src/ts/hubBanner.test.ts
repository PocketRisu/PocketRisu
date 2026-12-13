import { expect, test } from 'vitest'
import { sanitizeHubBanner } from './hubBanner'

test('Hub announcements keep formatting without loading remote media or styles', () => {
    expect(sanitizeHubBanner('<p class="announcement"><strong>News</strong><img src="https://example.invalid/banner.png"></p>'))
        .toBe('<p><strong>News</strong></p>')
    expect(sanitizeHubBanner(null)).toBe('')
})
