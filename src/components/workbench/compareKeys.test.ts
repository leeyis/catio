import { expect, it } from 'vitest'
import type { StructColumn } from '../../services/types'
import { compareKeyStatus, comparisonStructureFingerprint } from './compareKeys'
const col=(name:string,key:StructColumn['key']=''):StructColumn=>({name,key,type:'text',nullable:false,default:null,extra:'',comment:''})
const source={columns:[col('id','PK'),col('code')],indexes:[],fks:[]}
it('accepts either key order and requires every member of both primary keys',()=>{
  const target={columns:[col('code','PK'),col('id','PK')]}
  expect(compareKeyStatus(source,target,['code','id'])).toEqual({valid:true,unique:true})
  expect(compareKeyStatus(source,target,['id'])).toEqual({valid:true,unique:false})
})
it.each([[],['id','id'],['missing'],['__proto__']].map(keys=>({keys})))('rejects missing, duplicated or unknown keys $keys',({keys})=>{
  expect(compareKeyStatus(source,source,keys).valid).toBe(false)
})
it('does not infer unique constraints or column identities from comma-separated index text',()=>{
  const st={columns:[col('a,b','UNI'),col('c','UNI')],indexes:[{name:'partial',cols:'a,b,c',unique:true,method:'BTREE'}]}
  expect(compareKeyStatus(st,st,['a,b','c'])).toEqual({valid:true,unique:false})
})
it('tracks column and index changes in the revalidation fingerprint',()=>{
  expect(comparisonStructureFingerprint(source)).not.toBe(comparisonStructureFingerprint({...source,columns:[col('id'),col('code')]}))
  expect(comparisonStructureFingerprint(source)).not.toBe(comparisonStructureFingerprint({...source,indexes:[{name:'idx',cols:'code',unique:true,method:'BTREE'}]}))
})

it('accepts non-partial all-NOT-NULL structured unique indexes (WU-09) as write keys',()=>{
  const st={
    columns:[col('email','UNI'),col('tenant_id'),col('note')],
    indexes:[{
      name:'uq_tenant_email',
      cols:'tenant_id, email',
      unique:true,
      method:'btree',
      predicate:null,
      columnDefs:[
        {name:'tenant_id',nullable:false,expression:null},
        {name:'email',nullable:false,expression:null},
      ],
    }],
    fks:[],
  }
  expect(compareKeyStatus(st,st,['tenant_id','email'])).toEqual({valid:true,unique:true})
  expect(compareKeyStatus(st,st,['tenant_id'])).toEqual({valid:true,unique:false})
})

it('rejects partial unique indexes, nullable unique index columns, and expression unique indexes',()=>{
  const nullableCol=(name:string):StructColumn=>({name,key:'UNI',type:'text',nullable:true,default:null,extra:'',comment:''})
  const partial={
    columns:[col('email','UNI'),col('deleted_at')],
    indexes:[{
      name:'uq_active_email',
      cols:'email',
      unique:true,
      method:'btree',
      predicate:'deleted_at IS NULL',
      columnDefs:[{name:'email',nullable:false,expression:null}],
    }],
    fks:[],
  }
  expect(compareKeyStatus(partial,partial,['email'])).toEqual({valid:true,unique:false})

  const nullableIdx={
    columns:[nullableCol('email'),col('note')],
    indexes:[{
      name:'uq_nullable_email',
      cols:'email',
      unique:true,
      method:'btree',
      predicate:null,
      columnDefs:[{name:'email',nullable:true,expression:null}],
    }],
    fks:[],
  }
  expect(compareKeyStatus(nullableIdx,nullableIdx,['email'])).toEqual({valid:true,unique:false})

  const exprIdx={
    columns:[col('email','UNI')],
    indexes:[{
      name:'uq_lower_email',
      cols:'lower(email)',
      unique:true,
      method:'btree',
      predicate:null,
      columnDefs:[{name:'email',nullable:false,expression:'lower(email)'}],
    }],
    fks:[],
  }
  expect(compareKeyStatus(exprIdx,exprIdx,['email'])).toEqual({valid:true,unique:false})
})
