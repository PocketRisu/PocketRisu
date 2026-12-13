import { describe, expect, it } from 'vitest'
import { filterFolderGroups, groupByFolder } from './folders'

const folders = [{ id: 'a', name: 'A' }, { id: 'b', name: 'B' }]

describe('groupByFolder', () => {
    it('groups indexes by folder in folder order, uncategorized last', () => {
        const groups = groupByFolder(['b', undefined, 'a', 'b'], folders)
        expect(groups.map(g => [g.folder?.id ?? null, g.indexes])).toEqual([
            ['a', [2]],
            ['b', [0, 3]],
            [null, [1]],
        ])
    })

    it('treats items pointing at a missing folder as uncategorized', () => {
        const groups = groupByFolder(['gone', 'a'], folders)
        expect(groups.find(g => g.folder === null)?.indexes).toEqual([0])
    })

    it('always yields an uncategorized group even with no folders', () => {
        const groups = groupByFolder([undefined, undefined], [])
        expect(groups).toEqual([{ folder: null, indexes: [0, 1] }])
    })
})

describe('filterFolderGroups', () => {
    const all = groupByFolder(['a', 'b', 'a', 'missing'], folders)
    const labels = ['Alpha', 'Beta', 'Gamma', 'delta']

    it('keeps original indexes and leaves the full drag order intact', () => {
        expect(filterFolderGroups(all, labels, ' GAM ')).toEqual([{ folder: folders[0], indexes: [2] }])
        expect(filterFolderGroups(all, labels, 'delta')).toEqual([{ folder: null, indexes: [3] }])
        expect(filterFolderGroups(all, labels, '   ')).toBe(all)
        expect(all[0].indexes).toEqual([0, 2])
    })

    it('does not leave empty headers for unmatched searches', () => {
        expect(filterFolderGroups(all, labels, 'unmatched')).toEqual([])
    })
})
