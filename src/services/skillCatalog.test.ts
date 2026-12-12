import { describe, it, expect, beforeEach } from 'vitest'
import type { Skill } from './automation'
import {
  buildSkillBatch,
  filterSlashSkills,
  isSkillRecommendedForTarget,
  loadRecentSkillIds,
  parseLeadingSlash,
  recordRecentSkillId,
  skillDisplayDescription,
  skillDisplayName,
  skillMatchesQuery,
} from './skillCatalog'

function makeSkill(partial: Partial<Skill> & Pick<Skill, 'id' | 'name' | 'slug'>): Skill {
  return {
    scope: 'global',
    promptTemplate: 'check {{target}}',
    riskPolicy: 'readonly',
    source: { type: 'builtin', catalogVersion: 1 },
    version: 1,
    enabled: true,
    ownerId: 'local',
    description: '',
    targetKind: 'any',
    engines: [],
    tags: [],
    saveReport: false,
    ...partial,
  }
}

const SAMPLE_SKILLS: Skill[] = [
  makeSkill({ id: 'builtin-linux-health', slug: 'linux-health', name: 'Linux 主机与 GPU 综合体检', nameEn: 'Linux Host & GPU Health Check', description: 'USE 60秒体检', descriptionEn: '60s USE check', targetKind: 'ssh', tags: ['linux', 'gpu', '主机'], saveReport: true }),
  makeSkill({ id: 'builtin-gpu-probe', slug: 'gpu-probe', name: 'AI 服务器 GPU 深度巡检', nameEn: 'AI GPU Probe', description: '逐卡检查温度功耗Xid', targetKind: 'ssh', tags: ['gpu', 'nvidia', 'xid'], saveReport: true }),
  makeSkill({ id: 'builtin-disk-full', slug: 'disk-full', name: '磁盘空间与 Inode 排查', targetKind: 'ssh', tags: ['disk', 'inode'] }),
  makeSkill({ id: 'builtin-cpu-mem-diag', slug: 'cpu-mem-diag', name: 'CPU 飙高与内存 OOM 排查', targetKind: 'ssh', tags: ['cpu', 'oom'] }),
  makeSkill({ id: 'builtin-network-diag', slug: 'network-diag', name: '网络与端口故障排查', targetKind: 'ssh', tags: ['network', 'tcp'] }),
  makeSkill({ id: 'builtin-gp-health', slug: 'gp-health', name: 'Greenplum (GP) 集群巡检', targetKind: 'db', engines: ['greenplum', 'postgres'], tags: ['gp', 'greenplum'], saveReport: true }),
  makeSkill({ id: 'builtin-starrocks-health', slug: 'starrocks-health', name: 'StarRocks 集群巡检', targetKind: 'db', engines: ['starrocks', 'doris'], tags: ['sr', 'starrocks'], saveReport: true }),
  makeSkill({ id: 'builtin-dameng-health', slug: 'dameng-health', name: '达梦（DM8）数据库巡检', targetKind: 'db', engines: ['dameng'], tags: ['dm', '达梦'], saveReport: true }),
  makeSkill({ id: 'builtin-oracle-health', slug: 'oracle-health', name: 'Oracle 数据库巡检', targetKind: 'db', engines: ['oracle', 'oceanbase-oracle'], tags: ['ora', 'oracle'], saveReport: true }),
  makeSkill({ id: 'builtin-ddl-review', slug: 'ddl-review', name: 'DDL / SQL 上线前评审', targetKind: 'db', engines: [], tags: ['ddl', 'review'] }),
  makeSkill({ id: 'builtin-postmortem', slug: 'postmortem', name: '故障复盘报告生成', targetKind: 'any', engines: [], tags: ['rca', '复盘'], saveReport: true }),
]

beforeEach(() => {
  localStorage.clear()
})

describe('services/skillCatalog', () => {
  it('parseLeadingSlash triggers only on leading /token and ignores Unix paths in prose', () => {
    expect(parseLeadingSlash('/')).toBe('')
    expect(parseLeadingSlash('/gpu')).toBe('gpu')
    expect(parseLeadingSlash('/达梦')).toBe('达梦')
    expect(parseLeadingSlash('查看 /var/log/syslog')).toBeNull()
    expect(parseLeadingSlash('/gpu 重点看3号卡')).toBeNull()
    expect(parseLeadingSlash('')).toBeNull()
  })

  it('matches skills accurately by mode and database engine/profile', () => {
    const gp = SAMPLE_SKILLS.find(s => s.slug === 'gp-health')!
    const dm = SAMPLE_SKILLS.find(s => s.slug === 'dameng-health')!
    const ddl = SAMPLE_SKILLS.find(s => s.slug === 'ddl-review')!
    const gpu = SAMPLE_SKILLS.find(s => s.slug === 'gpu-probe')!

    expect(isSkillRecommendedForTarget(gpu, 'shell')).toBe(true)
    expect(isSkillRecommendedForTarget(gpu, 'sql', 'postgres', 'postgres')).toBe(false)
    expect(isSkillRecommendedForTarget(gp, 'sql', 'postgres', 'postgres')).toBe(true)
    expect(isSkillRecommendedForTarget(gp, 'sql', 'greenplum', 'postgres')).toBe(true)
    expect(isSkillRecommendedForTarget(dm, 'sql', 'dameng', 'jdbc')).toBe(true)
    expect(isSkillRecommendedForTarget(dm, 'sql', 'oracle', 'jdbc')).toBe(false)
    expect(isSkillRecommendedForTarget(ddl, 'sql', 'dameng', 'jdbc')).toBe(true)
  })

  it('filters slash candidates by slug, Chinese/English name, tags and engines with target recommendation first', () => {
    const res = filterSlashSkills(SAMPLE_SKILLS, '', 'sql', 'dameng', 'jdbc')
    expect(res.recommended.map(s => s.slug)).toContain('dameng-health')
    expect(res.recommended.map(s => s.slug)).toContain('ddl-review')
    expect(res.recommended.map(s => s.slug)).toContain('postmortem')
    expect(res.others.map(s => s.slug)).toContain('gpu-probe')

    const dmSearch = filterSlashSkills(SAMPLE_SKILLS, '达梦', 'shell')
    expect(dmSearch.flat.map(s => s.slug)).toEqual(['dameng-health'])

    const srSearch = filterSlashSkills(SAMPLE_SKILLS, 'sr', 'sql', 'starrocks', 'mysql')
    expect(srSearch.recommended.map(s => s.slug)).toContain('starrocks-health')

    // Slug prefix (/gpu -> gpu-probe) must outrank description/name mention (linux-health)
    const gpuSearch = filterSlashSkills(SAMPLE_SKILLS, 'gpu', 'shell')
    expect(gpuSearch.recommended[0].slug).toBe('gpu-probe')
  })

  it('persists recent skill IDs in localStorage and promotes newly used skills to front', () => {
    expect(loadRecentSkillIds()).toEqual([])
    recordRecentSkillId('builtin-gpu-probe')
    recordRecentSkillId('builtin-dameng-health')
    recordRecentSkillId('builtin-gpu-probe')
    expect(loadRecentSkillIds()).toEqual(['builtin-gpu-probe', 'builtin-dameng-health'])
  })

  it('builds 4-item swappable batches prioritizing recent relevant skills', () => {
    const page0 = buildSkillBatch(SAMPLE_SKILLS, ['builtin-disk-full', 'builtin-gpu-probe'], 'shell', undefined, undefined, 0, 4)
    expect(page0.items.length).toBe(4)
    expect(page0.items[0].id).toBe('builtin-disk-full')
    expect(page0.items[1].id).toBe('builtin-gpu-probe')
    expect(page0.totalPages).toBeGreaterThan(1)

    const page1 = buildSkillBatch(SAMPLE_SKILLS, ['builtin-disk-full', 'builtin-gpu-probe'], 'shell', undefined, undefined, 1, 4)
    expect(page1.items.map(s => s.id)).not.toEqual(page0.items.map(s => s.id))
  })

  it('returns localized name and description for zh and en', () => {
    const linux = SAMPLE_SKILLS[0]
    expect(skillDisplayName(linux, 'zh')).toBe('Linux 主机与 GPU 综合体检')
    expect(skillDisplayName(linux, 'en')).toBe('Linux Host & GPU Health Check')
    expect(skillDisplayDescription(linux, 'en')).toBe('60s USE check')
  })

  it('strips leading slash in skillMatchesQuery and avoids wire-protocol engine false positives', () => {
    const gpu = SAMPLE_SKILLS.find(s => s.slug === 'gpu-probe')!
    const gp = SAMPLE_SKILLS.find(s => s.slug === 'gp-health')!
    const sr = SAMPLE_SKILLS.find(s => s.slug === 'starrocks-health')!
    const mysqlSkill = makeSkill({ id: 'builtin-mysql-health', slug: 'mysql-health', name: 'MySQL', targetKind: 'db', engines: ['mysql', 'mariadb'] })
    const mongoSkill = makeSkill({ id: 'builtin-mongo-health', slug: 'mongo-health', name: 'MongoDB', targetKind: 'db', engines: ['mongodb'] })

    // Searching with leading '/' in SkillsPanel matches by slug
    expect(skillMatchesQuery(gpu, '/gpu')).toBe(true)
    expect(skillMatchesQuery(gpu, '/gpu-probe')).toBe(true)

    // StarRocks (engineId='starrocks', wire engine='mysql') must match starrocks-health, NOT mysql-health
    expect(isSkillRecommendedForTarget(sr, 'sql', 'starrocks', 'mysql')).toBe(true)
    expect(isSkillRecommendedForTarget(mysqlSkill, 'sql', 'starrocks', 'mysql')).toBe(false)

    // openGauss (engineId='opengauss', wire engine='postgres') must NOT falsely match Greenplum
    expect(isSkillRecommendedForTarget(gp, 'sql', 'opengauss', 'postgres')).toBe(false)

    // Wire-protocol fallback normalizes aliases (mongo -> mongodb) when engineId is absent
    expect(isSkillRecommendedForTarget(mongoSkill, 'sql', undefined, 'mongo')).toBe(true)

    // Malformed localStorage returns empty safely
    localStorage.setItem('catio.recentSkillIds', '{bad-json')
    expect(loadRecentSkillIds()).toEqual([])
  })
})
