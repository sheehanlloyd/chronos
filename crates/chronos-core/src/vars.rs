//! Variable inspection: evaluating `print` expressions and formatting typed values
//! against the current frame. Builds on the DWARF location evaluator
//! ([`crate::dwarfexpr`]), the expression parser ([`crate::expr`]), and the type
//! model from `chronos-dwarf`.

use crate::dwarfexpr::{self, ExprEnv, Location};
use crate::error::{CoreError, Result};
use crate::expr::{parse, Expr};
use crate::inferior::{Inferior, StackFrame};
use chronos_arch::{ModuleAddr, UserRegs, VirtAddr};
use chronos_dwarf::types::{Encoding, Type};
use chronos_dwarf::{LocationExpr, TypeKey};

/// The result of evaluating a `print` expression.
enum Eval {
    /// A typed object located in the program (memory/register/immediate).
    Lvalue { ty: Option<TypeKey>, loc: Location },
    /// A bare integer literal.
    Int(i64),
    /// A pointer value (from `&expr`) pointing at `pointee`.
    Pointer { pointee: Option<TypeKey>, addr: u64 },
}

/// The environment a location expression evaluates against for one frame.
struct FrameEnv<'a> {
    inf: &'a Inferior,
    frame: &'a StackFrame,
}

impl ExprEnv for FrameEnv<'_> {
    fn regs(&self) -> &UserRegs {
        &self.frame.regs
    }
    fn frame_base(&self) -> u64 {
        self.frame.cfa.raw()
    }
    fn module_to_virt(&self, module_addr: u64) -> u64 {
        self.inf.translator().to_virt(ModuleAddr(module_addr)).raw()
    }
    fn read_u64(&self, addr: VirtAddr) -> Result<u64> {
        let b = self.inf.read_mem(addr, 8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap_or([0; 8])))
    }
}

impl Inferior {
    /// The currently selected stack frame.
    pub fn selected_stack_frame(&self) -> Result<StackFrame> {
        let frames = self.backtrace()?;
        frames
            .get(self.selected_frame())
            .cloned()
            .ok_or_else(|| CoreError::Unexpected("selected frame is out of range".into()))
    }

    /// Evaluate and format a `print` expression in the selected frame.
    pub fn print_expression(&self, text: &str) -> Result<String> {
        let frame = self.selected_stack_frame()?;
        let ast = parse(text)?;
        let value = self.eval_expr(&ast, &frame)?;
        self.format_eval(value, &frame)
    }

    /// Formatted `(name, type, value)` for the parameters (`args`) or locals of the
    /// selected frame.
    pub fn frame_variables(&self, params: bool) -> Result<Vec<(String, String, String)>> {
        let frame = self.selected_stack_frame()?;
        let module_pc = self.frame_lookup_module(&frame);
        let Some(sp) = self.dwarf_info().subprogram_at(module_pc) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for var in sp.variables.iter().filter(|v| v.is_param == params) {
            if var.name.is_empty() || !in_scope(var.scope, module_pc.raw()) {
                continue;
            }
            let tyname = var
                .ty
                .map(|t| self.dwarf_info().types.name_of(t))
                .unwrap_or_else(|| "?".into());
            let value = match self.eval_named(&var.name, &frame) {
                Ok(ev) => self
                    .format_eval(ev, &frame)
                    .unwrap_or_else(|e| format!("<{e}>")),
                Err(e) => format!("<{e}>"),
            };
            out.push((var.name.clone(), tyname, value));
        }
        Ok(out)
    }

    /// The module PC used to look up debug info for a frame (call site for callers).
    fn frame_lookup_module(&self, frame: &StackFrame) -> ModuleAddr {
        let lookup = if frame.index == 0 {
            frame.pc.raw()
        } else {
            frame.pc.raw().wrapping_sub(1)
        };
        self.translator().to_module(VirtAddr(lookup))
    }

    /// Look up a named variable in scope in a frame and evaluate its location.
    /// Locals and parameters of the frame's function shadow file-scope variables;
    /// among file-scope variables the frame's own compilation unit is preferred.
    fn eval_named(&self, name: &str, frame: &StackFrame) -> Result<Eval> {
        let module_pc = self.frame_lookup_module(frame);
        let sp = self.dwarf_info().subprogram_at(module_pc);
        // Prefer the innermost in-scope variable of that name.
        let local = sp.and_then(|sp| {
            sp.variables
                .iter()
                .filter(|v| v.name == name && in_scope(v.scope, module_pc.raw()))
                .min_by_key(|v| v.scope.1 - v.scope.0)
        });
        let var = local
            .or_else(|| {
                self.dwarf_info()
                    .global_by_name(name, sp.map(|sp| sp.unit_index))
            })
            .ok_or_else(|| CoreError::Unexpected(format!("no variable named '{name}' in scope")))?;
        let expr =
            match &var.location {
                Some(LocationExpr::Expr(bytes)) => bytes.clone(),
                Some(LocationExpr::LocList(_)) => return Err(CoreError::Unexpected(
                    "variable uses a location list (only produced with optimisation; unsupported)"
                        .into(),
                )),
                None => return Err(CoreError::Unexpected(format!("'{name}' has no location"))),
            };
        let env = FrameEnv { inf: self, frame };
        let loc = dwarfexpr::eval(&expr, &env)?;
        Ok(Eval::Lvalue { ty: var.ty, loc })
    }

    /// Recursively evaluate an expression AST.
    fn eval_expr(&self, ast: &Expr, frame: &StackFrame) -> Result<Eval> {
        match ast {
            Expr::Ident(name) => self.eval_named(name, frame),
            Expr::Int(v) => Ok(Eval::Int(*v)),
            Expr::AddrOf(inner) => {
                let e = self.eval_expr(inner, frame)?;
                match e {
                    Eval::Lvalue {
                        ty,
                        loc: Location::Address(a),
                    } => Ok(Eval::Pointer {
                        pointee: ty,
                        addr: a.raw(),
                    }),
                    _ => Err(CoreError::Unexpected(
                        "cannot take the address of a non-lvalue".into(),
                    )),
                }
            }
            Expr::Deref(inner) => {
                let (pointee, addr) = self.as_pointer(inner, frame)?;
                Ok(Eval::Lvalue {
                    ty: pointee,
                    loc: Location::Address(VirtAddr(addr)),
                })
            }
            Expr::Field(inner, field) => {
                let e = self.eval_expr(inner, frame)?;
                self.member_access(e, field, frame)
            }
            Expr::Arrow(inner, field) => {
                let (pointee, addr) = self.as_pointer(inner, frame)?;
                let base = Eval::Lvalue {
                    ty: pointee,
                    loc: Location::Address(VirtAddr(addr)),
                };
                self.member_access(base, field, frame)
            }
            Expr::Index(inner, index) => {
                let idx = self.eval_index(index, frame)?;
                self.index_access(inner, idx, frame)
            }
        }
    }

    /// Interpret an expression as a pointer, returning `(pointee_type, address)`.
    fn as_pointer(&self, inner: &Expr, frame: &StackFrame) -> Result<(Option<TypeKey>, u64)> {
        match self.eval_expr(inner, frame)? {
            Eval::Pointer { pointee, addr } => Ok((pointee, addr)),
            Eval::Lvalue { ty, loc } => {
                let addr = self.read_scalar(&loc, 8, frame)?;
                let pointee = ty.and_then(|t| match self.dwarf_info().types.strip(t) {
                    Some((Type::Pointer { target, .. }, _)) => *target,
                    _ => None,
                });
                Ok((pointee, addr))
            }
            Eval::Int(v) => Ok((None, v as u64)),
        }
    }

    fn member_access(&self, base: Eval, field: &str, _frame: &StackFrame) -> Result<Eval> {
        let (ty, addr) = match base {
            Eval::Lvalue {
                ty: Some(ty),
                loc: Location::Address(a),
            } => (ty, a.raw()),
            _ => {
                return Err(CoreError::Unexpected(
                    "field access on a non-struct value".into(),
                ))
            }
        };
        let (sty, _) = self
            .dwarf_info()
            .types
            .strip(ty)
            .ok_or_else(|| CoreError::Unexpected("unresolved struct type".into()))?;
        let members = match sty {
            Type::Struct { members, .. } | Type::Union { members, .. } => members,
            _ => {
                return Err(CoreError::Unexpected(format!(
                    "'{field}': not a struct or union"
                )))
            }
        };
        let m = members
            .iter()
            .find(|m| m.name == field)
            .ok_or_else(|| CoreError::Unexpected(format!("no member '{field}'")))?;
        Ok(Eval::Lvalue {
            ty: m.ty,
            loc: Location::Address(VirtAddr(addr + m.offset)),
        })
    }

    fn eval_index(&self, index: &Expr, frame: &StackFrame) -> Result<i64> {
        match self.eval_expr(index, frame)? {
            Eval::Int(v) => Ok(v),
            Eval::Lvalue { ty, loc } => {
                let size = ty
                    .and_then(|t| self.dwarf_info().types.size_of(t))
                    .unwrap_or(8);
                Ok(self.read_scalar(&loc, size as usize, frame)? as i64)
            }
            Eval::Pointer { addr, .. } => Ok(addr as i64),
        }
    }

    fn index_access(&self, inner: &Expr, idx: i64, frame: &StackFrame) -> Result<Eval> {
        let base = self.eval_expr(inner, frame)?;
        let (elem_ty, base_addr) = match base {
            Eval::Lvalue {
                ty: Some(ty),
                loc: Location::Address(a),
            } => match self.dwarf_info().types.strip(ty) {
                Some((Type::Array { element, .. }, _)) => (*element, a.raw()),
                Some((Type::Pointer { target, .. }, _)) => {
                    (*target, self.read_scalar(&Location::Address(a), 8, frame)?)
                }
                _ => return Err(CoreError::Unexpected("indexing a non-array/pointer".into())),
            },
            Eval::Pointer { pointee, addr } => (pointee, addr),
            _ => return Err(CoreError::Unexpected("indexing a non-array/pointer".into())),
        };
        let esize = elem_ty
            .and_then(|t| self.dwarf_info().types.size_of(t))
            .unwrap_or(1);
        Ok(Eval::Lvalue {
            ty: elem_ty,
            loc: Location::Address(VirtAddr((base_addr as i64 + idx * esize as i64) as u64)),
        })
    }

    /// Read a scalar of `size` bytes from a location as a zero-extended u64.
    fn read_scalar(&self, loc: &Location, size: usize, frame: &StackFrame) -> Result<u64> {
        let bytes = match loc {
            Location::Address(a) => self.read_mem(*a, size.max(1))?,
            Location::Value(v) => v.to_le_bytes()[..size.min(8)].to_vec(),
            Location::Register(r) => reg(&frame.regs, *r)?.to_le_bytes()[..size.min(8)].to_vec(),
        };
        let mut buf = [0u8; 8];
        buf[..bytes.len().min(8)].copy_from_slice(&bytes[..bytes.len().min(8)]);
        Ok(u64::from_le_bytes(buf))
    }

    // ---- formatting --------------------------------------------------------

    fn format_eval(&self, e: Eval, frame: &StackFrame) -> Result<String> {
        match e {
            Eval::Int(v) => Ok(v.to_string()),
            Eval::Pointer { pointee, addr } => Ok(self.format_pointer(pointee, addr)),
            Eval::Lvalue { ty: None, loc } => {
                Ok(format!("{:#x}", self.read_scalar(&loc, 8, frame)?))
            }
            Eval::Lvalue { ty: Some(ty), loc } => self.format_typed(ty, &loc, frame, 0),
        }
    }

    fn format_typed(
        &self,
        ty: TypeKey,
        loc: &Location,
        frame: &StackFrame,
        depth: usize,
    ) -> Result<String> {
        let types = &self.dwarf_info().types;
        let (t, _key) = types
            .strip(ty)
            .ok_or_else(|| CoreError::Unexpected("unresolved type".into()))?;
        match t {
            Type::Base { encoding, size, .. } => self.format_base(*encoding, *size, loc, frame),
            Type::Pointer { target, .. } => {
                let addr = self.read_scalar(loc, 8, frame)?;
                Ok(self.format_pointer(*target, addr))
            }
            Type::Enum {
                enumerators, size, ..
            } => {
                let v = self.read_scalar(loc, *size as usize, frame)? as i64;
                Ok(enumerators
                    .iter()
                    .find(|e| e.value == v)
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| v.to_string()))
            }
            Type::Array { element, count } => {
                self.format_array(*element, *count, loc, frame, depth)
            }
            Type::Struct { members, .. } | Type::Union { members, .. } => {
                self.format_aggregate(members, loc, frame, depth)
            }
            Type::Void => Ok("void".into()),
            _ => Ok("<unsupported type>".into()),
        }
    }

    fn format_base(
        &self,
        encoding: Encoding,
        size: u64,
        loc: &Location,
        frame: &StackFrame,
    ) -> Result<String> {
        let raw = self.read_scalar(loc, size as usize, frame)?;
        Ok(match encoding {
            Encoding::Boolean => (if raw != 0 { "true" } else { "false" }).to_string(),
            Encoding::Unsigned => raw.to_string(),
            Encoding::Signed => sign_extend(raw, size).to_string(),
            Encoding::SignedChar | Encoding::UnsignedChar => {
                let byte = (raw & 0xff) as u8;
                format!("{} {}", byte, char_repr(byte))
            }
            Encoding::Float => match size {
                4 => format!("{}", f32::from_bits(raw as u32)),
                8 => format!("{}", f64::from_bits(raw)),
                _ => format!("{raw:#x}"),
            },
            Encoding::Other(_) => format!("{raw:#x}"),
        })
    }

    /// Format a pointer, dereferencing one level for `char *` to show the string.
    fn format_pointer(&self, pointee: Option<TypeKey>, addr: u64) -> String {
        if addr == 0 {
            return "0x0".to_string();
        }
        let is_char = pointee
            .and_then(|t| self.dwarf_info().types.strip(t))
            .map(|(t, _)| {
                matches!(
                    t,
                    Type::Base {
                        encoding: Encoding::SignedChar | Encoding::UnsignedChar,
                        ..
                    }
                )
            })
            .unwrap_or(false);
        if is_char {
            if let Some(s) = self.read_c_string(VirtAddr(addr), 200) {
                return format!("{addr:#x} \"{s}\"");
            }
        }
        format!("{addr:#x}")
    }

    fn format_array(
        &self,
        element: Option<TypeKey>,
        count: Option<u64>,
        loc: &Location,
        frame: &StackFrame,
        depth: usize,
    ) -> Result<String> {
        let Location::Address(base) = loc else {
            return Ok("<array not in memory>".into());
        };
        let types = &self.dwarf_info().types;
        // char[] renders as a string.
        let is_char = element
            .and_then(|t| types.strip(t))
            .map(|(t, _)| {
                matches!(
                    t,
                    Type::Base {
                        encoding: Encoding::SignedChar | Encoding::UnsignedChar,
                        ..
                    }
                )
            })
            .unwrap_or(false);
        let n = count.unwrap_or(0);
        if is_char {
            let cap = n.min(200) as usize;
            let bytes = self.read_mem(*base, cap.max(1))?;
            let s = c_string_from(&bytes);
            return Ok(format!("\"{s}\""));
        }
        let esize = element.and_then(|t| types.size_of(t)).unwrap_or(1).max(1);
        let cap = n.min(20);
        let mut parts = Vec::new();
        for i in 0..cap {
            let ea = Location::Address(VirtAddr(base.raw() + i * esize));
            match element {
                Some(et) => parts.push(self.format_typed(et, &ea, frame, depth + 1)?),
                None => parts.push("?".into()),
            }
        }
        let more = if n > cap { ", ..." } else { "" };
        Ok(format!("[{}{}]", parts.join(", "), more))
    }

    fn format_aggregate(
        &self,
        members: &[chronos_dwarf::Member],
        loc: &Location,
        frame: &StackFrame,
        depth: usize,
    ) -> Result<String> {
        if depth >= 4 {
            return Ok("{...}".into());
        }
        let Location::Address(base) = loc else {
            return Ok("<struct not in memory>".into());
        };
        let mut parts = Vec::new();
        for m in members {
            let ma = Location::Address(VirtAddr(base.raw() + m.offset));
            let val = match m.ty {
                Some(t) => self.format_typed(t, &ma, frame, depth + 1)?,
                None => "?".into(),
            };
            parts.push(format!("{} = {}", m.name, val));
        }
        Ok(format!("{{ {} }}", parts.join(", ")))
    }

    /// Read a NUL-terminated string from target memory, capped at `max` bytes.
    fn read_c_string(&self, addr: VirtAddr, max: usize) -> Option<String> {
        let bytes = self.read_mem(addr, max).ok()?;
        Some(c_string_from(&bytes))
    }
}

/// Value of DWARF register `reg` in `regs`.
fn reg(regs: &UserRegs, reg: u16) -> Result<u64> {
    match reg {
        0..=30 => Ok(regs.regs[reg as usize]),
        31 => Ok(regs.sp),
        32 => Ok(regs.pc),
        other => Err(CoreError::Unexpected(format!("invalid register {other}"))),
    }
}

fn in_scope(scope: (u64, u64), pc: u64) -> bool {
    pc >= scope.0 && pc < scope.1
}

fn sign_extend(raw: u64, size: u64) -> i64 {
    match size {
        1 => (raw as u8 as i8) as i64,
        2 => (raw as u16 as i16) as i64,
        4 => (raw as u32 as i32) as i64,
        _ => raw as i64,
    }
}

fn char_repr(byte: u8) -> String {
    if (0x20..=0x7e).contains(&byte) {
        format!("'{}'", byte as char)
    } else {
        format!("'\\x{byte:02x}'")
    }
}

/// Build a display string from bytes up to the first NUL, escaping non-printables.
fn c_string_from(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        if b == 0 {
            break;
        }
        if (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\' {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    s
}
