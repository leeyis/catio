import type { BinaryCell, LargeValueCell } from '../../services/types'

export const validBinaryHex = (value: unknown): value is string => typeof value === 'string' && /^0x(?:[0-9a-f]{2})*$/i.test(value)

export function binarySqlLiteral(value: unknown, engine: string): string {
  if (value == null) return 'NULL'
  if (!validBinaryHex(value)) throw new Error('Binary values require 0x followed by an even number of hexadecimal digits')
  const hex=value.slice(2)
  if (engine === 'postgres') return `decode('${hex}', 'hex')`
  if (engine === 'sqlserver') return `0x${hex}`
  if (engine === 'duckdb') return `from_hex('${hex}')`
  if (engine === 'clickhouse') return `unhex('${hex}')`
  return `X'${hex}'`
}

export function removeBinaryColumn(cells: BinaryCell[] | undefined, column: number): BinaryCell[] | undefined {
  if (!cells || column < 0) return cells
  return cells.filter(([,c])=>c!==column).map(([r,c])=>[r,c-(c>column?1:0)])
}

export function removeLargeValueColumn(
  cells: LargeValueCell[] | undefined,
  column: number,
): LargeValueCell[] | undefined {
  if (!cells || column < 0) return cells
  return cells
    .filter(lv => lv.column !== column)
    .map(lv => (lv.column > column ? { ...lv, column: lv.column - 1 } : lv))
}

export function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '0 B'
  if (bytes < 1024) return `${Math.round(bytes)} B`
  const kb = bytes / 1024
  if (kb < 1024) return `${kb.toFixed(1)} KB`
  const mb = kb / 1024
  if (mb < 1024) return `${mb.toFixed(1)} MB`
  return `${(mb / 1024).toFixed(2)} GB`
}

export function base64ToBytes(b64: string): Uint8Array {
  if (!b64) return new Uint8Array(0)
  const raw = atob(b64)
  const out = new Uint8Array(raw.length)
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i)
  return out
}

export function formatHexDump(bytes: Uint8Array, baseOffset = 0, bytesPerLine = 8): string {
  const lines: string[] = []
  const half = Math.floor(bytesPerLine / 2)
  for (let i = 0; i < bytes.length; i += bytesPerLine) {
    const addr = (baseOffset + i).toString(16).padStart(8, '0')
    let hexPart = ''
    let asciiPart = ''
    for (let j = 0; j < bytesPerLine; j++) {
      if (i + j < bytes.length) {
        const b = bytes[i + j]
        hexPart += b.toString(16).padStart(2, '0') + (j === half - 1 ? '  ' : ' ')
        asciiPart += b >= 0x20 && b <= 0x7e ? String.fromCharCode(b) : '.'
      } else {
        hexPart += j === half - 1 ? '    ' : '   '
      }
    }
    lines.push(`${addr}  ${hexPart} |${asciiPart}|`)
  }
  return lines.join('\n')
}

export function selectBinaryRows(cells: BinaryCell[] | undefined, rows: number[]): BinaryCell[] {
  const positions=new Map(rows.map((r,i)=>[r,i]))
  return (cells??[]).flatMap(([r,c]): BinaryCell[] => {
    const index=positions.get(r)
    return index === undefined ? [] : [[index,c]]
  })
}
