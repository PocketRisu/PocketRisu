// Direct assets are immutable in the browser cache. All views must use the
// same version, including thumbnails. Older servers omit the session header.
let suffix = ''

export function setAssetVersion(version: string | null) {
    suffix = version ? `?v=${encodeURIComponent(version)}` : ''
}

export function assetUrl(key: string): string {
    return `/api/asset/${Buffer.from(key, 'utf-8').toString('hex')}${suffix}`
}
