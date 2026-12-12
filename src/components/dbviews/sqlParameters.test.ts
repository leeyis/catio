import { describe, expect, it } from 'vitest'
import { extractSqlParameters, substituteSqlParameters } from './sqlParameters'

describe('sqlParameters', () => {
  it('extracts :name and ${name} parameters in order of first appearance', () => {
    const sql = 'SELECT * FROM orders WHERE amount >= :min_amount AND region = ${region} AND status = :min_amount'
    const res = extractSqlParameters(sql)
    expect(res.uniqueNames).toEqual(['min_amount', 'region'])
    expect(res.occurrences).toHaveLength(3)
    expect(res.occurrences[0]).toMatchObject({ name: 'min_amount', raw: ':min_amount', syntax: 'colon' })
    expect(res.occurrences[1]).toMatchObject({ name: 'region', raw: '${region}', syntax: 'brace' })
    expect(res.occurrences[2]).toMatchObject({ name: 'min_amount', raw: ':min_amount', syntax: 'colon' })
  })

  it('strictly skips single/double-quoted strings, dollar-quoted strings, line/block comments, and PG ::cast', () => {
    const sql = [
      "-- comment with :ignored_line and ${ignored_brace}",
      "/* block /* nested :ignored_nested */ :ignored_block */",
      "SELECT '12:30:00 :in_single ${not_param}' AS ts,",
      '  "col:name" AS qcol,',
      "  $$dollar :not_param ${also_not}$$ AS dcol,",
      "  amount::numeric(12,2),",
      "  created_at::timestamptz,",
      "  payload::jsonb->>'key'",
      "FROM public.orders",
      "WHERE amount >= :min_amount AND region = ${region} AND tenant = :tenant_id",
    ].join('\n')
    const res = extractSqlParameters(sql)
    expect(res.uniqueNames).toEqual(['min_amount', 'region', 'tenant_id'])
    expect(res.occurrences.map(o => o.raw)).toEqual([':min_amount', '${region}', ':tenant_id'])
  })

  it('does not treat := assignment or foo:bar identifier suffix as parameters', () => {
    const sql = "DO $$ BEGIN x := 1; END $$; SELECT a:=1, foo:bar, :real_param;"
    const res = extractSqlParameters(sql)
    expect(res.uniqueNames).toEqual(['real_param'])
  })

  it('substitutes bound parameters safely without mutating literals, casts, or comments', () => {
    const sql = "SELECT ':min_amount', amount::numeric FROM orders WHERE amount >= :min_amount AND region = ${region} AND note = :note"
    const out = substituteSqlParameters(sql, {
      min_amount: { value: '250.50', mode: 'auto' },
      region: { value: "cn-'east'", mode: 'string' },
      note: { value: '', mode: 'null' },
    })
    expect(out.missing).toEqual([])
    expect(out.sql).toBe("SELECT ':min_amount', amount::numeric FROM orders WHERE amount >= 250.50 AND region = 'cn-''east''' AND note = NULL")
  })

  it('reports missing unbound parameters without rewriting them', () => {
    const sql = 'SELECT * FROM orders WHERE id = :id AND status = ${status}'
    const out = substituteSqlParameters(sql, {
      id: { value: '42', mode: 'number' },
    })
    expect(out.missing).toEqual(['status'])
    expect(out.sql).toBe('SELECT * FROM orders WHERE id = 42 AND status = ${status}')
  })
})
