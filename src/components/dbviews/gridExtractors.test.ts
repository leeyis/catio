import { describe, expect, it } from 'vitest'
import { extractGridRows, EXTRACTOR_PRESETS } from './gridExtractors'

const columns = ['id', 'name', 'note']
const rows: unknown[][] = [
  [1, "O'Brien", 'hello, world'],
  [2, 'Alice', null],
]

describe('gridExtractors (built on copySql.ts)', () => {
  it('exposes all 7 expected preset formats', () => {
    expect(EXTRACTOR_PRESETS.map(p => p.id)).toEqual([
      'csv',
      'tsv',
      'sql-insert',
      'sql-update',
      'json',
      'markdown',
      'custom',
    ])
  })

  it('extracts RFC 4180 CSV with and without headers', () => {
    const withHdr = extractGridRows({ format: 'csv', columns, rows, includeHeaders: true })
    expect(withHdr).toBe('id,name,note\n1,O\'Brien,"hello, world"\n2,Alice,')

    const noHdr = extractGridRows({ format: 'csv', columns, rows, includeHeaders: false })
    expect(noHdr).toBe('1,O\'Brien,"hello, world"\n2,Alice,')
  })

  it('extracts TSV escaping tabs and newlines cleanly', () => {
    const out = extractGridRows({
      format: 'tsv',
      columns: ['id', 'bio'],
      rows: [[1, 'a\tb\nc']],
      includeHeaders: true,
    })
    expect(out).toBe('id\tbio\n1\ta b c')
  })

  it('delegates SQL INSERT to copySql with dialect quoting and binary metadata', () => {
    const out = extractGridRows({
      format: 'sql-insert',
      columns: ['id', 'payload'],
      rows: [[7, '0xdead']],
      table: 'blobs',
      schema: 'public',
      dialect: 'postgres',
      binaryCells: [[0, 1]],
    })
    expect(out).toBe('INSERT INTO "public"."blobs" ("id", "payload") VALUES (7, decode(\'dead\', \'hex\'));')
  })

  it('delegates SQL UPDATE to copySql supporting composite PK and virtual keyOverride', () => {
    const outPk = extractGridRows({
      format: 'sql-update',
      columns,
      rows: [[1, "O'Brien", 'ok']],
      table: 'users',
      dialect: 'mysql',
      pk: ['id'],
    })
    expect(outPk).toBe("UPDATE `users` SET `name` = 'O''Brien', `note` = 'ok' WHERE `id` = 1;")

    const outCtid = extractGridRows({
      format: 'sql-update',
      columns: ['name'],
      rows: [['Alice']],
      table: 'notes',
      dialect: 'sqlite',
      pk: [],
      keyOverride: { column: '_rowid_', values: [42] },
    })
    expect(outCtid).toBe('UPDATE "notes" SET "name" = \'Alice\' WHERE "_rowid_" = 42;')
  })

  it('extracts JSON array and Markdown table', () => {
    const jsonOut = extractGridRows({ format: 'json', columns, rows })
    expect(JSON.parse(jsonOut)).toEqual([
      { id: 1, name: "O'Brien", note: 'hello, world' },
      { id: 2, name: 'Alice', note: null },
    ])

    const mdOut = extractGridRows({ format: 'markdown', columns: ['id', 'name'], rows: [[1, 'a|b']] })
    expect(mdOut).toContain('| id')
    expect(mdOut).toContain('a\\|b')
  })

  it('renders custom template with named columns, positional indexes, row number, table, and wrapper', () => {
    const out = extractGridRows({
      format: 'custom',
      columns,
      rows,
      table: 'orders',
      customTemplate: {
        prefix: 'VALUES\n',
        rowTemplate: '  /* #{{$row}} {{$table}} */ ({{id}}, {{1}}, {{note}})',
        rowSeparator: ',\n',
        suffix: ';',
        nullToken: 'NULL',
      },
    })
    expect(out).toBe(
      "VALUES\n  /* #1 orders */ (1, O'Brien, hello, world),\n  /* #2 orders */ (2, Alice, NULL);",
    )
  })
})
