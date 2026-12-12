import { describe, expect, it } from 'vitest'
import { analyzeSqlDocument, minifySql } from './sqlAnalysisCore'

describe('sqlAnalysisCore', () => {
  it('computes statement spans, parameters, table refs, fold ranges, and CST diagnostics', () => {
    const sql = [
      'WITH recent AS (',
      '  SELECT o.id, o.amount',
      '  FROM public.orders o',
      '  WHERE o.amount >= :min_amount',
      ')',
      'SELECT * FROM recent;',
      '',
      'SELECT region, COUNT(*) FROM public.orders WHERE ammount > 0 GROUP BY region;',
    ].join('\n')

    const res = analyzeSqlDocument({
      seq: 7,
      sql,
      engine: 'postgres',
      schema: {
        defaultSchema: 'public',
        namespaces: [
          {
            name: 'public',
            status: 'loaded',
            tables: [{ name: 'orders' }, { name: 'customers' }],
            views: [],
          },
        ],
        columnCatalogs: {
          public: {
            orders: ['id', 'customer_id', 'amount', 'region', 'status'],
            customers: ['id', 'company_name'],
          },
        },
      },
      checkReferences: true,
    })

    expect(res.seq).toBe(7)
    expect(res.statements).toHaveLength(2)
    expect(res.statements[0].startLine).toBe(1)
    expect(res.statements[0].sql).toContain('WITH recent AS')
    expect(res.statements[1].startLine).toBe(8)
    expect(res.statements[1].sql).toContain('GROUP BY region')

    expect(res.parameters.map(p => p.name)).toEqual(['min_amount'])
    expect(res.foldRanges.length).toBeGreaterThan(0)
    expect(res.referencedTables.some(r => r.table === 'orders' && r.schema === 'public')).toBe(true)

    const unknownCol = res.diagnostics.find(d => d.code === 'unknownColumn')
    expect(unknownCol).toBeDefined()
    expect(unknownCol?.values?.name).toBe('ammount')
    expect(unknownCol?.suggestion).toBe('amount')
  })

  it('handles a 500 KB SQL script accurately and quickly without hanging', () => {
    const unit = "SELECT id, amount::numeric, 'hello;world' FROM public.orders WHERE region = :region AND id = 12345;\n"
    const count = Math.ceil(512 * 1024 / unit.length)
    const bigSql = unit.repeat(count)
    expect(bigSql.length).toBeGreaterThan(500 * 1024)

    const started = performance.now()
    const res = analyzeSqlDocument({
      seq: 99,
      sql: bigSql,
      engine: 'postgres',
      checkReferences: true,
    })
    const elapsed = performance.now() - started

    expect(res.seq).toBe(99)
    expect(res.statements.length).toBe(count)
    expect(res.parameters.length).toBe(count)
    expect(elapsed).toBeLessThan(2000)
  })

  it('minifies SQL safely without altering string literals or quoted identifiers', () => {
    const sql = [
      '-- leading comment',
      'SELECT  o."first  name",',
      "  'keep   spaces -- and /* not comment */' AS txt",
      'FROM public.orders o /* block comment */',
      'WHERE o.amount >= 10;',
    ].join('\n')
    const compact = minifySql(sql, 'postgres')
    expect(compact).not.toContain('\n')
    expect(compact).toContain("'keep   spaces -- and /* not comment */'")
    expect(compact).toContain('"first  name"')
    expect(compact).toContain('FROM public.orders o WHERE o.amount >= 10;')
  })
})
