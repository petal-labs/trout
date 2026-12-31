//! Versioned, length-prefixed UTF-8 components. No platform-sized integers or enum casts.
use super::*;

const HEADER: &[u8] = b"trout-decl\x01";
const MODULE_HEADER: &[u8] = b"trout-module\x01";
const KINDS: [Kind; 9] = [
    Kind::Function,
    Kind::Ghost,
    Kind::Struct,
    Kind::Enum,
    Kind::Variant,
    Kind::Alias,
    Kind::Constant,
    Kind::Spec,
    Kind::Extern,
];

fn put(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(
        &u32::try_from(s.len())
            .expect("identity component too long")
            .to_le_bytes(),
    );
    out.extend_from_slice(s.as_bytes());
}

fn list(out: &mut Vec<u8>, values: &[String]) {
    out.extend_from_slice(
        &u32::try_from(values.len())
            .expect("too many components")
            .to_le_bytes(),
    );
    for s in values {
        put(out, s);
    }
}

fn number(bytes: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.split_off(..4)?.try_into().ok()?) as usize)
}

fn string(bytes: &mut &[u8]) -> Option<String> {
    let len = number(bytes)?;
    Some(std::str::from_utf8(bytes.split_off(..len)?).ok()?.into())
}

fn strings(bytes: &mut &[u8]) -> Option<Vec<String>> {
    let count = number(bytes)?;
    if count > bytes.len() / 4 {
        return None;
    }
    (0..count).map(|_| string(bytes)).collect()
}

impl ModuleId {
    fn put_components(&self, out: &mut Vec<u8>) {
        let pkg = &self.package;
        for s in [&pkg.name, &pkg.version, &pkg.source, &pkg.locator] {
            put(out, s);
        }
        list(out, &self.segments);
    }

    fn read_components(bytes: &mut &[u8]) -> Option<Self> {
        let package = Arc::new(PackageId {
            name: string(bytes)?,
            version: string(bytes)?,
            source: string(bytes)?,
            locator: string(bytes)?,
        });
        Some(Self {
            package,
            segments: strings(bytes)?,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = MODULE_HEADER.to_vec();
        self.put_components(&mut out);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut bytes = bytes.strip_prefix(MODULE_HEADER)?;
        let module = Self::read_components(&mut bytes)?;
        bytes.is_empty().then_some(module)
    }
}

impl DeclarationId {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        self.name.module.put_components(&mut out);
        list(&mut out, &self.name.owner);
        out.push(
            KINDS
                .iter()
                .position(|k| *k == self.kind)
                .expect("known kind") as u8,
        );
        put(&mut out, &self.name.name);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut bytes = bytes.strip_prefix(HEADER)?;
        let module = Arc::new(ModuleId::read_components(&mut bytes)?);
        let owner = strings(&mut bytes)?.into();
        let kind = *KINDS.get(usize::from(*bytes.split_off_first()?))?;
        let name = DeclarationName {
            module,
            owner,
            space: kind.space(),
            name: string(&mut bytes)?,
        };
        bytes.is_empty().then_some(Self { name, kind })
    }
}
