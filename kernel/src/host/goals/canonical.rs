//! GOAL-CANON/1 strict JSON canonicalizer and domain-separated SHA-256.
//! Rejects duplicate keys, floats/exponents, -0, out-of-safe-range integers,
//! lone surrogates, invalid escapes/JSON/UTF-8. Object keys sort by UTF-8 bytes;
//! arrays preserve order; strings use minimal JSON escapes without normalization.
use serde_json::{Map, Value};
use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt::Write;
pub const SAFE_INT_MAX: i64 = 9_007_199_254_740_991;
#[derive(Clone,Debug,PartialEq,Eq)] pub enum CjValue { Null, Bool(bool), Int(i64), String(String), Array(Vec<CjValue>), Object(BTreeMap<String,CjValue>) }
fn write_canonical_str(s:&str,out:&mut String){
 out.push('"');
 let bytes=s.as_bytes();
 let mut plain_start=0usize;
 let mut idx=0usize;
 while idx<bytes.len(){
  let b=bytes[idx];
  let esc=match b{
   b'"'=>"\\\"",
   b'\\'=>"\\\\",
   0x08=>"\\b",
   b'\t'=>"\\t",
   b'\n'=>"\\n",
   0x0c=>"\\f",
   b'\r'=>"\\r",
   0..=0x1f=>{
    if plain_start<idx{out.push_str(&s[plain_start..idx]);}
    let _=write!(out,"\\u{:04x}",b as u32);
    idx+=1;
    plain_start=idx;
    continue;
   }
   _=>{idx+=1;continue;}
  };
  if plain_start<idx{out.push_str(&s[plain_start..idx]);}
  out.push_str(esc);
  idx+=1;
  plain_start=idx;
 }
 if plain_start<bytes.len(){out.push_str(&s[plain_start..]);}
 out.push('"');
}
fn check_json_safe_int(n:&serde_json::Number)->Result<i64,String>{
 if let Some(i)=n.as_i64(){
  if -SAFE_INT_MAX<=i&&i<=SAFE_INT_MAX{Ok(i)}else{Err("integer outside GOAL-CANON/1 safe range".into())}
 }else if let Some(u)=n.as_u64(){
  if u<=SAFE_INT_MAX as u64{Ok(u as i64)}else{Err("integer outside GOAL-CANON/1 safe range".into())}
 }else{
  Err("GOAL-CANON/1 accepts safe integers only (no float/exponent)".into())
 }
}
fn write_json_object(m:&Map<String,Value>,skip_key:Option<&str>,out:&mut String)->Result<(),String>{
 out.push('{');
 let already_sorted=m.keys().zip(m.keys().skip(1)).all(|(a,b)|a<b);
 let mut first=true;
 if already_sorted{
  for(k,v)in m{
   if skip_key==Some(k.as_str()){continue;}
   if !first{out.push(',');}
   first=false;
   write_canonical_str(k,out);
   out.push(':');
   write_json_value(v,out)?;
  }
 }else{
  let mut entries:Vec<(&str,&Value)>=m.iter().filter(|(k,_)|skip_key!=Some(k.as_str())).map(|(k,v)|(k.as_str(),v)).collect();
  entries.sort_unstable_by(|(a,_),(b,_)|a.cmp(b));
  for(k,v)in entries{
   if !first{out.push(',');}
   first=false;
   write_canonical_str(k,out);
   out.push(':');
   write_json_value(v,out)?;
  }
 }
 out.push('}');
 Ok(())
}
fn write_json_value(v:&Value,out:&mut String)->Result<(),String>{
 match v{
  Value::Null=>out.push_str("null"),
  Value::Bool(true)=>out.push_str("true"),
  Value::Bool(false)=>out.push_str("false"),
  Value::Number(n)=>{let i=check_json_safe_int(n)?;let _=write!(out,"{i}");}
  Value::String(s)=>write_canonical_str(s,out),
  Value::Array(a)=>{
   out.push('[');
   for(i,elem)in a.iter().enumerate(){if i>0{out.push(',');}write_json_value(elem,out)?;}
   out.push(']');
  }
  Value::Object(m)=>write_json_object(m,None,out)?,
 }
 Ok(())
}
impl CjValue {
 pub fn from_json(v:&Value)->Result<Self,String>{match v{Value::Null=>Ok(Self::Null),Value::Bool(b)=>Ok(Self::Bool(*b)),Value::String(s)=>Ok(Self::String(s.clone())),Value::Array(a)=>Ok(Self::Array(a.iter().map(Self::from_json).collect::<Result<Vec<_>,_>>()?)),Value::Object(m)=>{let mut o=BTreeMap::new();for(k,v)in m{o.insert(k.clone(),Self::from_json(v)?);}Ok(Self::Object(o))},Value::Number(n)=>Ok(Self::Int(check_json_safe_int(n)?))}}
 pub fn encode(&self)->String{let mut out=String::new();self.write(&mut out);out}
 fn write(&self,out:&mut String){match self{Self::Null=>out.push_str("null"),Self::Bool(true)=>out.push_str("true"),Self::Bool(false)=>out.push_str("false"),Self::Int(i)=>{let _=write!(out,"{i}");},Self::String(s)=>write_canonical_str(s,out),Self::Array(a)=>{out.push('[');for(i,v)in a.iter().enumerate(){if i>0{out.push(',')}v.write(out)}out.push(']')},Self::Object(o)=>{out.push('{');for(i,(k,v))in o.iter().enumerate(){if i>0{out.push(',')}write_canonical_str(k,out);out.push(':');v.write(out)}out.push('}')}}}
}
pub fn parse(input:&str)->Result<CjValue,String>{let mut p=Parser{s:input,b:input.as_bytes(),i:0};p.ws();let v=p.value()?;p.ws();if p.i!=p.b.len(){return Err(format!("trailing input at byte {}",p.i));}Ok(v)}
pub fn canonicalize_json(input:&str)->Result<String,String>{Ok(parse(input)?.encode())}
pub fn canonicalize_value(v:&Value)->Result<String,String>{let mut out=String::new();write_json_value(v,&mut out)?;Ok(out)}
pub fn hash_bytes(domain:&str,canonical:&[u8])->String{let mut input=Vec::with_capacity(domain.len()+1+canonical.len());input.extend_from_slice(domain.as_bytes());input.push(0);input.extend_from_slice(canonical);crate::checkpoint::hex_bytes(&crate::native::sha256(&input))}
pub fn hash_canonical(domain:&str,canonical:&str)->String{hash_bytes(domain,canonical.as_bytes())}
pub fn hash_json(domain:&str,raw_json:&str)->Result<String,String>{Ok(hash_canonical(domain,&canonicalize_json(raw_json)?))}
pub fn hash_value(domain:&str,v:&Value)->Result<String,String>{Ok(hash_canonical(domain,&canonicalize_value(v)?))}
pub fn hash_without_hash_field(domain:&str,record:&Value,hash_field:&str)->Result<String,String>{let o=record.as_object().ok_or("record must be JSON object")?;if !o.contains_key(hash_field){return Err(format!("missing {hash_field}"));}let mut canonical=String::new();write_json_object(o,Some(hash_field),&mut canonical)?;Ok(hash_canonical(domain,&canonical))}
struct Parser<'a>{s:&'a str,b:&'a[u8],i:usize}
impl<'a> Parser<'a>{
 fn ws(&mut self){while self.i<self.b.len()&&matches!(self.b[self.i],b' '|b'\n'|b'\r'|b'\t'){self.i+=1}}
 fn value(&mut self)->Result<CjValue,String>{if self.i>=self.b.len(){return Err("unexpected end of JSON".into());}match self.b[self.i]{b'n'=>{self.lit("null")?;Ok(CjValue::Null)},b't'=>{self.lit("true")?;Ok(CjValue::Bool(true))},b'f'=>{self.lit("false")?;Ok(CjValue::Bool(false))},b'"'=>Ok(CjValue::String(self.string()?)),b'['=>self.array(),b'{'=>self.object(),b'-'|b'0'..=b'9'=>self.integer(),_=>Err(format!("invalid JSON token at byte {}",self.i))}}
 fn lit(&mut self,l:&str)->Result<(),String>{if self.s[self.i..].starts_with(l){self.i+=l.len();Ok(())}else{Err(format!("invalid literal at byte {}",self.i))}}
 fn integer(&mut self)->Result<CjValue,String>{let neg=self.b[self.i]==b'-';if neg{self.i+=1;if self.i>=self.b.len(){return Err("lone minus".into())}}
  let digit_start=self.i;
  if self.b[self.i]==b'0'{if neg{return Err("negative zero forbidden".into())}self.i+=1;if self.i<self.b.len()&&(self.b[self.i].is_ascii_digit()||matches!(self.b[self.i],b'.'|b'e'|b'E')){return Err("leading zero or float forbidden".into())}}
  else if (b'1'..=b'9').contains(&self.b[self.i]){self.i+=1;while self.i<self.b.len()&&self.b[self.i].is_ascii_digit(){self.i+=1}if self.i<self.b.len()&&matches!(self.b[self.i],b'.'|b'e'|b'E'){return Err("float/exponent forbidden by GOAL-CANON/1".into())}}
  else{return Err("invalid integer".into())}
  let digits=&self.s[digit_start..self.i];if digits.len()>17{return Err("integer outside GOAL-CANON/1 safe range".into())}let mag:i64=digits.parse().map_err(|_| "integer parse overflow")?;if mag>SAFE_INT_MAX{return Err("integer outside GOAL-CANON/1 safe range".into())}Ok(CjValue::Int(if neg{-mag}else{mag}))}
 fn string(&mut self)->Result<String,String>{if self.b.get(self.i)!=Some(&b'"'){return Err("expected string".into())}self.i+=1;let mut out=String::new();loop{if self.i>=self.b.len(){return Err("unterminated string".into())}let b=self.b[self.i];if b==b'"'{self.i+=1;return Ok(out)}if b==b'\\'{self.i+=1;let e=*self.b.get(self.i).ok_or("truncated escape")?;self.i+=1;match e{b'"'=>out.push('"'),b'\\'=>out.push('\\'),b'/'=>out.push('/'),b'b'=>out.push('\u{8}'),b'f'=>out.push('\u{c}'),b'n'=>out.push('\n'),b'r'=>out.push('\r'),b't'=>out.push('\t'),b'u'=>{let u=self.hex4()?;if (0xD800..=0xDBFF).contains(&u){if self.i+2>self.b.len()||&self.b[self.i..self.i+2]!=b"\\u"{return Err("lone high surrogate".into())}self.i+=2;let lo=self.hex4()?;if !(0xDC00..=0xDFFF).contains(&lo){return Err("invalid surrogate pair".into())}let cp=0x10000+(((u as u32)-0xD800)<<10)+((lo as u32)-0xDC00);out.push(char::from_u32(cp).ok_or("invalid codepoint")?)}else if (0xDC00..=0xDFFF).contains(&u){return Err("lone low surrogate".into())}else{out.push(char::from_u32(u as u32).ok_or("invalid unicode escape")?)}},_=>return Err(format!("invalid escape \\{}",e as char))}}
   else if b<0x20{return Err("unescaped control character in string".into())}else if b<0x80{out.push(b as char);self.i+=1}else{let c=self.s[self.i..].chars().next().ok_or("invalid UTF-8")?;out.push(c);self.i+=c.len_utf8()}}}
 fn hex4(&mut self)->Result<u16,String>{if self.i+4>self.b.len(){return Err("truncated unicode escape".into())}let raw=&self.s[self.i..self.i+4];self.i+=4;u16::from_str_radix(raw,16).map_err(|_| "invalid unicode escape".into())}
 fn array(&mut self)->Result<CjValue,String>{self.i+=1;self.ws();let mut out=Vec::new();if self.b.get(self.i)==Some(&b']'){self.i+=1;return Ok(CjValue::Array(out))}loop{out.push(self.value()?);self.ws();match self.b.get(self.i){Some(b',')=>{self.i+=1;self.ws()},Some(b']')=>{self.i+=1;return Ok(CjValue::Array(out))},_=>return Err("expected , or ]".into())}}}
 fn object(&mut self)->Result<CjValue,String>{self.i+=1;self.ws();let mut out=BTreeMap::new();if self.b.get(self.i)==Some(&b'}'){self.i+=1;return Ok(CjValue::Object(out))}loop{self.ws();let k=self.string()?;self.ws();if self.b.get(self.i)!=Some(&b':'){return Err("expected :".into())}self.i+=1;self.ws();let v=self.value()?;match out.entry(k){Entry::Occupied(e)=>return Err(format!("duplicate object key: {}",e.key())),Entry::Vacant(e)=>{e.insert(v);}}self.ws();match self.b.get(self.i){Some(b',')=>{self.i+=1;self.ws()},Some(b'}')=>{self.i+=1;return Ok(CjValue::Object(out))},_=>return Err("expected , or }".into())}}}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonicalize_value_and_hash_without_field_match_cj_ast() {
        let value = json!({
            "z": [true, false, null, -42, SAFE_INT_MAX, -SAFE_INT_MAX],
            "a": "hi\"\n\t\\\u{0001}中",
            "hash": "deadbeef",
            "nested": {"b": 1, "a": 0}
        });
        assert_eq!(canonicalize_value(&value).unwrap(), CjValue::from_json(&value).unwrap().encode());
        let mut stripped = value.as_object().unwrap().clone();
        stripped.remove("hash");
        let expected_hash = hash_canonical("GOAL-CANON/1", &CjValue::from_json(&Value::Object(stripped)).unwrap().encode());
        assert_eq!(hash_without_hash_field("GOAL-CANON/1", &value, "hash").unwrap(), expected_hash);
        assert!(hash_without_hash_field("GOAL-CANON/1", &value, "absent").is_err());
        assert!(canonicalize_value(&json!(1.25)).is_err());
        assert!(parse(r#"{"a":1,"a":2}"#).is_err());
    }
}
