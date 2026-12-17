export function isValidGoogleServiceAccountEmail(email: string): boolean {
    if (typeof email !== 'string') return false
    const trimmed = email.trim()
    const atIndex = trimmed.indexOf('@')
    if (atIndex <= 0 || atIndex !== trimmed.lastIndexOf('@')) return false
    const local = trimmed.slice(0, atIndex)
    const domain = trimmed.slice(atIndex + 1).toLowerCase()
    if (!local || /\s/.test(local) || !domain || /\s/.test(domain) || domain.includes(':')) return false
    if (domain.startsWith('.') || domain.endsWith('.') || domain.includes('..')) return false
    let parsedHost: string
    try {
        const url = new URL(`https://${domain}`)
        if (url.pathname !== '/' || url.search || url.hash || url.port || url.username || url.password) {
            return false
        }
        parsedHost = url.hostname.toLowerCase()
    } catch {
        return false
    }
    if (parsedHost !== domain) return false
    if (!/^[a-z0-9-]+(\.[a-z0-9-]+)*$/.test(parsedHost)) return false
    return parsedHost === 'gserviceaccount.com' || parsedHost.endsWith('.gserviceaccount.com')
}
