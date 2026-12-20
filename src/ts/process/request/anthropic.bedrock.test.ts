import { afterEach, describe, expect, test, vi } from 'vitest'
import { Sha256 } from '@aws-crypto/sha256-js'
import { HttpRequest } from '@smithy/protocol-http'
import { SignatureV4 } from '@smithy/signature-v4'
import { LLMFormat } from 'src/ts/model/types'

vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => ({}) }))
vi.mock('src/ts/model/modellist', async () => await import('src/ts/model/types'))
vi.mock('src/ts/globalApi.svelte', () => ({ globalFetch: vi.fn(), fetchNative: vi.fn(), textifyReadableStream: vi.fn() }))
vi.mock('src/ts/observer.svelte', () => ({ registerClaudeObserver: vi.fn() }))
vi.mock('src/ts/util', () => ({ replaceAsync: async (text: string) => text, simplifySchema: vi.fn(), sleep: vi.fn() }))
vi.mock('../mcp/mcp', () => ({ callTool: vi.fn(), decodeToolCall: vi.fn(), encodeToolCall: vi.fn() }))
vi.mock('../templates/jsonSchema', () => ({ extractJSON: vi.fn() }))

import { requestClaude } from './anthropic'

const credentials = {
    accessKeyId: 'AKIAIOSFODNN7EXAMPLE',
    secretAccessKey: 'wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY',
}

afterEach(() => vi.useRealTimers())

describe('AWS request signing', () => {
    test('matches the published AWS SigV4 S3 example', async () => {
        // https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html
        const signer = new SignatureV4({ credentials, region: 'us-east-1', service: 's3', sha256: Sha256, uriEscapePath: false })
        const request = new HttpRequest({
            method: 'GET', protocol: 'https:', hostname: 'examplebucket.s3.amazonaws.com', path: '/test.txt',
            headers: { host: 'examplebucket.s3.amazonaws.com', range: 'bytes=0-9' },
        })
        const signed = await signer.sign(request, { signingDate: new Date('2013-05-24T00:00:00Z') })
        expect(signed.headers.authorization).toBe('AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41')
    })

    test('builds and signs the actual Bedrock request offline', async () => {
        vi.useFakeTimers()
        vi.setSystemTime(new Date('2013-05-24T00:00:00Z'))
        const result = await requestClaude({
            formated: [{ role: 'user', content: 'Hello', cachePoint: false }],
            aiModel: 'claude', key: `${credentials.accessKeyId}:${credentials.secretAccessKey}:us-east-1`,
            maxTokens: 32, previewBody: true, mode: 'model',
            modelInfo: { id: 'claude', internalID: 'anthropic.claude-3-sonnet-20240229-v1:0', format: LLMFormat.AWSBedrockClaude, parameters: [], flags: [] },
        } as any)
        expect(result.type).toBe('success')
        const preview = JSON.parse(result.result as string)
        expect(preview.url).toBe('https://bedrock-runtime.us-east-1.amazonaws.com/model/us.anthropic.claude-3-sonnet-20240229-v1:0/invoke')
        expect(preview.body).toEqual({ messages: [{ role: 'user', content: [{ type: 'text', text: 'Hello' }] }], max_tokens: 32, anthropic_version: 'bedrock-2023-05-31' })
        expect(preview.headers['x-amz-date']).toBe('20130524T000000Z')
        expect(preview.headers['x-amz-content-sha256']).toBe('5d9ae985e3684409ff64887a5f7702393cb1451a03ee3f35c9f12993c6dac70a')
        // Expected signature independently calculated from the canonical request using HMAC-SHA256.
        expect(preview.headers.authorization).toBe('AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/bedrock/aws4_request, SignedHeaders=accept;content-type;host;x-amz-content-sha256;x-amz-date, Signature=d5fe4f920f1a1a5c31bf68906ea97bb4873839c12689d59751f46c8e4ecb0fe9')
    })
})
