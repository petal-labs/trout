//! Check the declarations needed to name a signature or interpret its contracts.
//! References come from the same binder used for bodies and spec locks.
use super::*;

impl Bind<'_> {
    pub(super) fn check_surface(&self, item: &mut TopItem) -> Result<(), ManifestError> {
        let refs = self.references.borrow();
        let check = |visibility: Visibility, span: Span| -> Result<(), ManifestError> {
            if visibility == Visibility::Module {
                return Ok(());
            }
            for (&(start, end), m) in self
                .local_member_reads
                .borrow()
                .range((span.start, 0)..=(span.end, usize::MAX))
            {
                if end <= span.end && m.visibility < visibility {
                    return Err(error(format!(
                        "{}API exposes inaccessible {} at {start}..{end}; defined at {}:{}..{}",
                        visibility.prefix(),
                        m.name,
                        m.file.display(),
                        m.span.start,
                        m.span.end
                    )));
                }
            }
            for (&(start, end), r) in refs.range((span.start, 0)..=(span.end, usize::MAX)) {
                if let Some(m) = &r.member
                    && end <= span.end
                    && m.visibility < visibility
                {
                    return Err(error(format!(
                        "{}API exposes inaccessible {} at {start}..{end}; defined at {}:{}..{}",
                        visibility.prefix(),
                        m.name,
                        m.file.display(),
                        m.span.start,
                        m.span.end
                    )));
                }
                let d = &r.declaration;
                if end <= span.end && d.visibility < visibility {
                    return Err(error(format!(
                        "{}API exposes inaccessible {}::{} at {start}..{end}; defined at {}:{}..{}",
                        visibility.prefix(),
                        d.module,
                        d.name,
                        d.file.display(),
                        d.span.start,
                        d.span.end
                    )));
                }
            }
            Ok(())
        };
        let record = |visibility: Visibility, s: &StructDecl| -> Result<(), ManifestError> {
            for g in &s.generics {
                check(visibility, g.span)?;
            }
            for f in &s.fields {
                check(visibility.min(f.visibility), f.ty.span)?;
            }
            for c in &s.invariants {
                check(visibility, c.span)?;
            }
            Ok(())
        };
        let vis = item.visibility;
        match &mut item.kind {
            TopItemKind::Fn(f) | TopItemKind::GhostFn(f) => check(vis, f.sig.span)?,
            TopItemKind::Struct(s) => record(vis, s)?,
            TopItemKind::Enum(_) | TopItemKind::TypeAlias(_) => check(vis, item.span)?,
            TopItemKind::Const(c) => check(vis, c.ty.span)?,
            TopItemKind::ExternBlock(b) => {
                for sig in &b.fns {
                    check(
                        b.visibility.get(&sig.span.start).copied().unwrap_or(vis),
                        sig.span,
                    )?;
                }
            }
            TopItemKind::Spec(s) => {
                for bound in &s.bounds {
                    check(vis, bound.span)?;
                }
                for g in &s.generics {
                    check(vis, g.span)?;
                }
                for m in &s.members {
                    let access = vis.min(m.visibility);
                    match &m.kind {
                        SpecMemberKind::Struct(s) => record(access, s)?,
                        SpecMemberKind::FnSig(s) => check(access, s.span)?,
                        SpecMemberKind::GhostFn(f) => check(access, f.sig.span)?,
                        SpecMemberKind::Const(c) => check(access, c.ty.span)?,
                        SpecMemberKind::Import(_) => {}
                        _ => check(access, m.span)?,
                    }
                }
            }
            TopItemKind::Impl(i) => {
                let mut cap = Visibility::Public;
                for span in std::iter::once(i.path.span).chain(i.for_type.iter().map(|t| t.span)) {
                    if let Some(r) = refs.get(&(span.start, span.end)) {
                        cap = cap.min(r.declaration.visibility);
                    }
                }
                for m in &mut i.members {
                    m.visibility = cap.min(m.visibility);
                    let vis = m.visibility;
                    match &m.kind {
                        ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => {
                            check(vis, f.sig.span)?
                        }
                        ImplMemberKind::Const(c) => check(vis, c.ty.span)?,
                        ImplMemberKind::Import(_) => {}
                    }
                }
            }
        }
        Ok(())
    }
}
