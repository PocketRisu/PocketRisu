import { describe, expect, test } from 'vitest'
import { isValidGoogleServiceAccountEmail } from './googleEmail'

describe('isValidGoogleServiceAccountEmail', () => {
    test('accepts legitimate Google service account addresses', () => {
        expect(isValidGoogleServiceAccountEmail('svc@demo-project.iam.gserviceaccount.com')).toBe(true)
        expect(isValidGoogleServiceAccountEmail('  123456-compute@developer.gserviceaccount.com  ')).toBe(true)
        expect(isValidGoogleServiceAccountEmail('my-app@appspot.gserviceaccount.com')).toBe(true)
        expect(isValidGoogleServiceAccountEmail('bot@gserviceaccount.com')).toBe(true)
        expect(isValidGoogleServiceAccountEmail('SVC@DEMO.IAM.GSERVICEACCOUNT.COM')).toBe(true)
    })

    test('rejects host-confusion, substring-bypass, and malformed inputs', () => {
        const badInputs = [
            '',
            'not-an-email',
            '@gserviceaccount.com',
            'svc@',
            'a@b@demo.iam.gserviceaccount.com',
            'attacker@gserviceaccount.com.evil.com',
            'attacker@notgserviceaccount.com',
            'gserviceaccount.com@evil.com',
            'attacker@evil.com/gserviceaccount.com',
            'attacker@evil.com?gserviceaccount.com',
            'attacker@evil.com#gserviceaccount.com',
            'svc@gserviceaccount.com:443',
            'svc@a..gserviceaccount.com',
            'svc@.gserviceaccount.com',
            'svc@gserviceaccount.com.',
            'svc name@demo.iam.gserviceaccount.com',
            'svc@demo.iam.gserviceaccount.com/extra',
        ]
        for (const bad of badInputs) {
            expect(isValidGoogleServiceAccountEmail(bad), bad).toBe(false)
        }
        expect(isValidGoogleServiceAccountEmail(null as unknown as string)).toBe(false)
        expect(isValidGoogleServiceAccountEmail(123 as unknown as string)).toBe(false)
    })
})
