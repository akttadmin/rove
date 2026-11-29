//! Numeric/geometry value bindings. Luau's Vector3 remains the VM's native
//! vector value; the other values are immutable Rust userdata.
use mlua::{
    AnyUserData, Lua, MetaMethod, Result, UserData, UserDataFields, UserDataMethods, Value, Vector,
};
use serde_json::{json, Value as Json};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vector2 {
    pub x: f64,
    pub y: f64,
}
impl Vector2 {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
    fn magnitude(self) -> f64 {
        self.x.hypot(self.y)
    }
}
pub fn push_vector2(lua: &Lua, x: f64, y: f64) -> Result<AnyUserData> {
    lua.create_userdata(Vector2::new(x, y))
}
fn vector2_result(lua: &Lua, x: f64, y: f64) -> Result<AnyUserData> {
    if !x.is_finite() || !y.is_finite() {
        return Err(mlua::Error::RuntimeError(
            "Vector2 result must be finite".into(),
        ));
    }
    lua.create_userdata(Vector2::new(x, y))
}
impl fmt::Display for Vector2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 160];
        let s = format_c_numbers(&mut buf, &[self.x, self.y], 17);
        f.write_str(s)
    }
}
fn format_c_numbers<'a>(buf: &'a mut [u8], values: &[f64], precision: i32) -> &'a str {
    let mut offset = 0usize;
    for (idx, &value) in values.iter().enumerate() {
        if idx > 0 && offset + 2 < buf.len() {
            buf[offset] = b',';
            buf[offset + 1] = b' ';
            offset += 2;
        }
        let rem = buf.len().saturating_sub(offset);
        if rem <= 1 {
            break;
        }
        // libc formatting matches the legacy native binding's %g output.
        let written = unsafe {
            libc::snprintf(
                buf.as_mut_ptr().add(offset).cast(),
                rem,
                b"%.*g\0".as_ptr().cast(),
                precision,
                value,
            )
        };
        if written > 0 {
            offset = (offset + written as usize).min(buf.len() - 1);
        }
    }
    std::str::from_utf8(&buf[..offset]).unwrap_or("")
}
impl UserData for Vector2 {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Vector2");
        f.add_field_method_get("X", |_, v| Ok(v.x));
        f.add_field_method_get("Y", |_, v| Ok(v.y));
        // Lowercase aliases used by builtin camera scripts.
        f.add_field_method_get("x", |_, v| Ok(v.x));
        f.add_field_method_get("y", |_, v| Ok(v.y));
        f.add_field_method_get("Magnitude", |_, v| Ok(v.magnitude()));
        f.add_field_method_get("magnitude", |_, v| Ok(v.magnitude()));
        for name in ["Unit", "unit"] {
            f.add_field_method_get(name, |lua, v| {
                let m = v.magnitude();
                lua.create_userdata(if m == 0.0 {
                    Self::new(f64::NAN, f64::NAN)
                } else {
                    Self::new(v.x / m, v.y / m)
                })
            });
        }
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |lua, v, ()| {
            let mut buf = [0u8; 160];
            let s = format_c_numbers(&mut buf, &[v.x, v.y], 17);
            lua.create_string(s.as_bytes())
        });
        m.add_meta_method(MetaMethod::NewIndex, |_, _, (k, _): (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(format!(
                "Vector2 values are immutable ({k:?})"
            )))
        });
        m.add_meta_method(MetaMethod::Add, |lua, a, b: AnyUserData| {
            let b = b.borrow::<Self>()?;
            vector2_result(lua, a.x + b.x, a.y + b.y)
        });
        m.add_meta_method(MetaMethod::Sub, |lua, a, b: AnyUserData| {
            let b = b.borrow::<Self>()?;
            vector2_result(lua, a.x - b.x, a.y - b.y)
        });
        m.add_meta_function(MetaMethod::Mul, |lua, (a, b): (Value, Value)| {
            match (a, b) {
                (Value::UserData(a), Value::UserData(b)) => {
                    let a = a.borrow::<Self>()?;
                    let b = b.borrow::<Self>()?;
                    vector2_result(lua, a.x * b.x, a.y * b.y)
                }
                (Value::UserData(a), Value::Number(n)) => {
                    let a = a.borrow::<Self>()?;
                    if !n.is_finite() {
                        return Err(mlua::Error::RuntimeError(
                            "multiplier must be finite".into(),
                        ));
                    }
                    vector2_result(lua, a.x * n, a.y * n)
                }
                (Value::UserData(a), Value::Integer(n)) => {
                    let a = a.borrow::<Self>()?;
                    let n = n as f64;
                    vector2_result(lua, a.x * n, a.y * n)
                }
                (Value::Number(n), Value::UserData(b)) => {
                    let b = b.borrow::<Self>()?;
                    if !n.is_finite() {
                        return Err(mlua::Error::RuntimeError(
                            "multiplier must be finite".into(),
                        ));
                    }
                    vector2_result(lua, n * b.x, n * b.y)
                }
                (Value::Integer(n), Value::UserData(b)) => {
                    let b = b.borrow::<Self>()?;
                    let n = n as f64;
                    vector2_result(lua, n * b.x, n * b.y)
                }
                _ => Err(mlua::Error::RuntimeError(
                    "Vector2 multiplication expects a Vector2 and number or Vector2".into(),
                )),
            }
        });
        for (meta, floor_div) in [(MetaMethod::Div, false), (MetaMethod::IDiv, true)] {
            m.add_meta_function(meta, move |lua, (a, b): (Value, Value)| {
                let finish = |x: f64, y: f64| {
                    if floor_div {
                        vector2_result(lua, x.floor(), y.floor())
                    } else {
                        vector2_result(lua, x, y)
                    }
                };
                match (a, b) {
                    (Value::UserData(a), Value::UserData(b)) => {
                        let a = a.borrow::<Self>()?;
                        let b = b.borrow::<Self>()?;
                        if b.x == 0.0 || b.y == 0.0 {
                            return Err(mlua::Error::RuntimeError(
                                "Vector2 divisor components must be nonzero".into(),
                            ));
                        }
                        finish(a.x / b.x, a.y / b.y)
                    }
                    (Value::UserData(a), Value::Number(n)) if n.is_finite() && n != 0.0 => {
                        let a = a.borrow::<Self>()?;
                        finish(a.x / n, a.y / n)
                    }
                    (Value::UserData(a), Value::Integer(n)) if n != 0 => {
                        let a = a.borrow::<Self>()?;
                        let n = n as f64;
                        finish(a.x / n, a.y / n)
                    }
                    (Value::Number(n), Value::UserData(b)) if n.is_finite() => {
                        let b = b.borrow::<Self>()?;
                        if b.x == 0.0 || b.y == 0.0 {
                            return Err(mlua::Error::RuntimeError(
                                "Vector2 divisor components must be nonzero".into(),
                            ));
                        }
                        finish(n / b.x, n / b.y)
                    }
                    (Value::Integer(n), Value::UserData(b)) => {
                        let b = b.borrow::<Self>()?;
                        if b.x == 0.0 || b.y == 0.0 {
                            return Err(mlua::Error::RuntimeError(
                                "Vector2 divisor components must be nonzero".into(),
                            ));
                        }
                        let n = n as f64;
                        finish(n / b.x, n / b.y)
                    }
                    _ => Err(mlua::Error::RuntimeError(
                        "Vector2 divisor must be nonzero".into(),
                    )),
                }
            });
        }
        m.add_meta_method(MetaMethod::Unm, |lua, a, ()| {
            vector2_result(lua, -a.x, -a.y)
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>()
                .map(|b| a.x == b.x && a.y == b.y)
                .unwrap_or(false))
        });
        for name in ["Dot", "dot"] {
            m.add_method(name, |_, a, b: AnyUserData| {
                let b = b.borrow::<Self>()?;
                Ok(a.x * b.x + a.y * b.y)
            });
        }
        for name in ["Cross", "cross"] {
            m.add_method(name, |_, a, b: AnyUserData| {
                let b = b.borrow::<Self>()?;
                Ok(a.x * b.y - a.y * b.x)
            });
        }
        for name in ["Lerp", "lerp"] {
            m.add_method(name, |lua, a, (b, t): (AnyUserData, f64)| {
                if !t.is_finite() {
                    return Err(mlua::Error::RuntimeError("alpha must be finite".into()));
                }
                let b = b.borrow::<Self>()?;
                vector2_result(lua, a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
            });
        }
        m.add_method("Angle", |_, a, (b, signed): (AnyUserData, Option<Value>)| {
            let signed = match signed {
                None | Some(Value::Nil) => false,
                Some(Value::Boolean(flag)) => flag,
                Some(_) => {
                    return Err(mlua::Error::RuntimeError(
                        "Vector2:Angle signed flag must be a boolean".into(),
                    ))
                }
            };
            let b = b.borrow::<Self>()?;
            let v = (a.x * b.y - a.y * b.x).atan2(a.x * b.x + a.y * b.y);
            Ok((if signed { v } else { v.abs() }) as f32 as f64)
        });
        m.add_method("Abs", |lua, a, ()| {
            vector2_result(lua, a.x.abs(), a.y.abs())
        });
        m.add_method("Floor", |lua, a, ()| {
            vector2_result(lua, a.x.floor(), a.y.floor())
        });
        m.add_method("Ceil", |lua, a, ()| {
            vector2_result(lua, a.x.ceil(), a.y.ceil())
        });
        m.add_method("Sign", |lua, a, ()| {
            vector2_result(lua, sign(a.x), sign(a.y))
        });
        m.add_method("FuzzyEq", |_, a, (b, eps): (AnyUserData, Option<f64>)| {
            let b = b.borrow::<Self>()?;
            let e = eps.unwrap_or(1e-5);
            if !e.is_finite() || e.abs() > 0.1 {
                return Err(mlua::Error::RuntimeError(
                    "The eps value provided to FuzzyEq should be a small positive value <= 0.1"
                        .into(),
                ));
            }
            Ok(fuzzy(a.x, b.x, e.abs()) && fuzzy(a.y, b.y, e.abs()))
        });
        m.add_method("Min", |lua, a, others: mlua::MultiValue| {
            let mut v = *a;
            for o in &others {
                let Value::UserData(ud) = o else {
                    return Err(mlua::Error::RuntimeError("Vector2 expected".into()));
                };
                let o = ud.borrow::<Self>()?;
                v.x = v.x.min(o.x);
                v.y = v.y.min(o.y);
            }
            lua.create_userdata(v)
        });
        m.add_method("Max", |lua, a, others: mlua::MultiValue| {
            let mut v = *a;
            for o in &others {
                let Value::UserData(ud) = o else {
                    return Err(mlua::Error::RuntimeError("Vector2 expected".into()));
                };
                let o = ud.borrow::<Self>()?;
                v.x = v.x.max(o.x);
                v.y = v.y.max(o.y);
            }
            lua.create_userdata(v)
        });
    }
}
fn sign(v: f64) -> f64 {
    if v > 0.0 {
        1.0
    } else if v < 0.0 {
        -1.0
    } else {
        0.0
    }
}
fn fuzzy(a: f64, b: f64, e: f64) -> bool {
    let (a, b, e) = (a as f32, b as f32, e as f32);
    a == b || (a - b).abs() <= e * (1.0 + a.abs())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color3 {
    pub r: f64,
    pub g: f64,
    pub b: f64,
}
impl Color3 {
    fn valid(self) -> bool {
        self.r.is_finite() && self.g.is_finite() && self.b.is_finite()
    }
    fn hex_bytes(self) -> [u8; 6] {
        let input = crate::engine_color3::Color3Value {
            r: self.r,
            g: self.g,
            b: self.b,
        };
        crate::engine_color3::to_hex(input).unwrap_or(*b"000000")
    }
    fn hsv(self) -> (f64, f64, f64) {
        let input = crate::engine_color3::Color3Value {
            r: self.r,
            g: self.g,
            b: self.b,
        };
        crate::engine_color3::to_hsv(input)
            .map(|h| (h.h, h.s, h.v))
            .unwrap_or((0., 0., 0.))
    }
}
fn color3_from_engine(c: crate::engine_color3::Color3Value) -> Color3 {
    Color3 {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}
impl UserData for Color3 {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Color3");
        f.add_field_method_get("R", |_, v| Ok(v.r));
        f.add_field_method_get("G", |_, v| Ok(v.g));
        f.add_field_method_get("B", |_, v| Ok(v.b));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |lua, v, ()| {
            let mut buf = [0u8; 192];
            let s = format_c_numbers(&mut buf, &[v.r, v.g, v.b], 6);
            lua.create_string(s.as_bytes())
        });
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(
                "Color3 values are immutable".into(),
            ))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_method("Lerp", |lua, a, (b, t): (AnyUserData, f64)| {
            let b = *b.borrow::<Self>()?;
            let a = crate::engine_color3::Color3Value {
                r: a.r,
                g: a.g,
                b: a.b,
            };
            let b = crate::engine_color3::Color3Value {
                r: b.r,
                g: b.g,
                b: b.b,
            };
            let c = crate::engine_color3::lerp(a, b, t)
                .map(|c| Self {
                    r: c.r,
                    g: c.g,
                    b: c.b,
                })
                .ok_or_else(|| {
                    mlua::Error::RuntimeError("Color3 components must be finite".into())
                })?;
            if !c.valid() {
                return Err(mlua::Error::RuntimeError(
                    "Color3 components must be finite".into(),
                ));
            }
            lua.create_userdata(c)
        });
        m.add_method("ToHSV", |_, c, ()| Ok(c.hsv()));
        m.add_method("ToHex", |lua, c, ()| lua.create_string(&c.hex_bytes()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntVec {
    pub dim: u8,
    pub v: [i32; 3],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vector2int16(pub IntVec);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vector3int16(pub IntVec);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionI {
    pub min: IntVec,
    pub max: IntVec,
}
fn narrow(n: f64) -> i32 {
    crate::engine_datatypes::narrow(n)
}
fn lua_number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => *n,
        Some(Value::Integer(n)) => *n as f64,
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.),
        _ => 0.,
    }
}
fn int_text(v: &IntVec) -> String {
    if v.dim == 2 {
        format!("{}, {}", v.v[0], v.v[1])
    } else {
        format!("{}, {}, {}", v.v[0], v.v[1], v.v[2])
    }
}
fn int_data(u: &AnyUserData) -> Result<IntVec> {
    if let Ok(v) = u.borrow::<Vector2int16>() {
        return Ok(v.0);
    }
    if let Ok(v) = u.borrow::<Vector3int16>() {
        return Ok(v.0);
    }
    Err(mlua::Error::RuntimeError("integer vector expected".into()))
}
fn int_result(lua: &Lua, v: IntVec) -> Result<AnyUserData> {
    if v.dim == 2 {
        lua.create_userdata(Vector2int16(v))
    } else {
        lua.create_userdata(Vector3int16(v))
    }
}
macro_rules! impl_int_vector {
    ($ty:ty,$dim:expr,$typename:expr) => {
        impl UserData for $ty {
            fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
                f.add_meta_field("__type", $typename);
                for (i, k) in ["X", "Y", "Z", "x", "y", "z"].iter().enumerate() {
                    let i = i % 3;
                    if i >= $dim {
                        continue;
                    }
                    f.add_field_method_get(*k, move |_, value| Ok(value.0.v[i]));
                }
            }
            fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
                m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(int_text(&v.0)));
                m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
                    Err::<(), _>(mlua::Error::RuntimeError(
                        "integer vector and region values are immutable".into(),
                    ))
                });
                m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
                    Ok(int_data(&b).map(|b| a.0 == b).unwrap_or(false))
                });
                m.add_meta_method(MetaMethod::Unm, |lua, a, ()| {
                    int_result(
                        lua,
                        IntVec {
                            dim: $dim,
                            v: a.0.v.map(|x| narrow(-(x as f64))),
                        },
                    )
                });
                for (meta, op) in [
                    (MetaMethod::Add, 0),
                    (MetaMethod::Sub, 1),
                    (MetaMethod::Mul, 2),
                    (MetaMethod::Div, 3),
                ] {
                    m.add_meta_function(meta, move |lua, (a, b): (Value, Value)| {
                        intop(lua, a, b, op)
                    });
                }
            }
        }
    };
}
impl_int_vector!(Vector2int16, 2, "Vector2int16");
impl_int_vector!(Vector3int16, 3, "Vector3int16");
fn numeric_scalar(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) => Some(*n),
        _ => None,
    }
}
fn intop(lua: &Lua, a: Value, b: Value, op: u8) -> Result<AnyUserData> {
    let (left_vec, right_vec, left_scalar, right_scalar) = match (&a, &b) {
        (Value::UserData(a), Value::UserData(b)) => {
            (Some(int_data(a)?), Some(int_data(b)?), None, None)
        }
        (Value::UserData(a), _) => (Some(int_data(a)?), None, None, numeric_scalar(&b)),
        (_, Value::UserData(b)) => (Some(int_data(b)?), None, numeric_scalar(&a), None),
        _ => (None, None, numeric_scalar(&a), numeric_scalar(&b)),
    };
    let (base, other, scalar_left) = if let Some(a) = left_vec {
        (a, right_vec, left_scalar.is_some())
    } else if let Some(b) = right_vec {
        (b, None, true)
    } else {
        return Err(mlua::Error::RuntimeError("integer vector expected".into()));
    };
    if scalar_left && op != 2 {
        return Err(mlua::Error::RuntimeError(
            "only scalar multiplication supports a left scalar".into(),
        ));
    }
    if other.is_none() && op < 2 {
        return Err(mlua::Error::RuntimeError(
            "integer vector addition and subtraction require matching vectors".into(),
        ));
    }
    let scalar = if scalar_left {
        left_scalar
    } else {
        right_scalar
    };
    if other.is_none() && scalar.is_none() {
        return Err(mlua::Error::RuntimeError(
            "integer vector operand mismatch".into(),
        ));
    }
    if let Some(v) = other {
        if v.dim != base.dim {
            return Err(mlua::Error::RuntimeError(
                "integer vectors must match dimensions".into(),
            ));
        }
    }
    let mut vals = [0; 3];
    for i in 0..base.dim as usize {
        let av = base.v[i] as f64;
        let x = if let Some(v) = other {
            v.v[i] as f64
        } else {
            let mut s = scalar.unwrap_or(0.0);
            s = (s as f32) as f64;
            if op == 2 && base.dim == 3 {
                s = narrow(s) as f64;
            }
            s
        };
        let (l, r) = if scalar_left { (x, av) } else { (av, x) };
        if op == 3 && base.dim == 2 && r == 0.0 {
            return Err(mlua::Error::RuntimeError(
                "Vector2int16 division by zero".into(),
            ));
        }
        vals[i] = narrow(match op {
            0 => l + r,
            1 => l - r,
            2 => l * r,
            _ => l / r,
        });
    }
    int_result(
        lua,
        IntVec {
            dim: base.dim,
            v: vals,
        },
    )
}
impl UserData for RegionI {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Region3int16");
        f.add_field_method_get("Min", |lua, v| lua.create_userdata(Vector3int16(v.min)));
        f.add_field_method_get("Max", |lua, v| lua.create_userdata(Vector3int16(v.max)));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(
                "integer vector and region values are immutable".into(),
            ))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!(
                "{}, {}, {}; {}, {}, {}",
                v.min.v[0], v.min.v[1], v.min.v[2], v.max.v[0], v.max.v[1], v.max.v[2]
            ))
        });
    }
}

/// Installs numeric globals. CFrame is installed by its dedicated module.
pub fn install(lua: &Lua) -> Result<()> {
    let globals = lua.globals();
    let v2 = lua.create_table()?;
    v2.set(
        "new",
        lua.create_function(|lua, (x, y): (Option<f64>, Option<f64>)| {
            let value = Vector2::new(x.unwrap_or(0.0), y.unwrap_or(0.0));
            if value.x.is_nan() || value.y.is_nan() {
                return Err(mlua::Error::RuntimeError(
                    "Vector2 components must not be NaN".into(),
                ));
            }
            lua.create_userdata(value)
        })?,
    )?;
    for (n, x, y) in [
        ("zero", 0., 0.),
        ("one", 1., 1.),
        ("xAxis", 1., 0.),
        ("yAxis", 0., 1.),
    ] {
        v2.set(n, lua.create_userdata(Vector2::new(x, y))?)?;
    }
    for (name, maximum) in [("Min", false), ("Max", true)] {
        v2.set(
            name,
            lua.create_function(move |lua, args: mlua::MultiValue| {
                let mut it = args.iter();
                let Some(Value::UserData(first)) = it.next() else {
                    return Err(mlua::Error::RuntimeError(
                        "Vector2.Min/Max needs at least one argument".into(),
                    ));
                };
                let mut value = *first.borrow::<Vector2>()?;
                for item in it {
                    let Value::UserData(ud) = item else {
                        return Err(mlua::Error::RuntimeError("Vector2 expected".into()));
                    };
                    let item = ud.borrow::<Vector2>()?;
                    if maximum {
                        value.x = value.x.max(item.x);
                        value.y = value.y.max(item.y);
                    } else {
                        value.x = value.x.min(item.x);
                        value.y = value.y.min(item.y);
                    }
                }
                lua.create_userdata(value)
            })?,
        )?;
    }
    v2.set_readonly(true);
    globals.set("Vector2", v2)?;
    let col = lua.create_table()?;
    col.set(
        "new",
        lua.create_function(|lua, (r, g, b): (Option<f64>, Option<f64>, Option<f64>)| {
            let c = Color3 {
                r: r.unwrap_or(0.),
                g: g.unwrap_or(0.),
                b: b.unwrap_or(0.),
            };
            if !c.valid() {
                return Err(mlua::Error::RuntimeError(
                    "Color3 components must be finite".into(),
                ));
            }
            lua.create_userdata(c)
        })?,
    )?;
    col.set(
        "fromRGB",
        lua.create_function(|lua, (r, g, b): (f64, f64, f64)| {
            let value = crate::engine_color3::from_rgb(r, g, b).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3 components must be finite".into())
            })?;
            lua.create_userdata(color3_from_engine(value))
        })?,
    )?;
    col.set(
        "fromHSV",
        lua.create_function(|lua, (h, s, v): (f64, f64, f64)| {
            let value = crate::engine_color3::from_hsv(h, s, v).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3 components must be finite".into())
            })?;
            lua.create_userdata(color3_from_engine(value))
        })?,
    )?;
    col.set(
        "fromHex",
        lua.create_function(|lua, args: mlua::MultiValue| {
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects a single hex string".into(),
                ));
            }
            let Some(Value::String(s)) = args.front() else {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects a string".into(),
                ));
            };
            let bytes = s.as_bytes();
            let bare = bytes.strip_prefix(b"#").unwrap_or(&bytes);
            if bare.len() != 3 && bare.len() != 6 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects three or six hexadecimal digits".into(),
                ));
            }
            let value = crate::engine_color3::from_hex(&bytes).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3.fromHex expects hexadecimal digits".into())
            })?;
            lua.create_userdata(color3_from_engine(value))
        })?,
    )?;
    col.set(
        "toHSV",
        lua.create_function(|_, args: mlua::MultiValue| {
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.toHSV expects a single Color3".into(),
                ));
            }
            let Some(Value::UserData(c)) = args.front() else {
                return Err(mlua::Error::RuntimeError("Color3 expected".into()));
            };
            Ok(c.borrow::<Color3>()?.hsv())
        })?,
    )?;
    col.set_readonly(true);
    globals.set("Color3", col)?;
    install_int_ctor(lua, &globals, "Vector2int16", 2)?;
    install_int_ctor(lua, &globals, "Vector3int16", 3)?;
    let region = lua.create_table()?;
    region.set(
        "new",
        lua.create_function(
            |lua, (min, max): (Option<AnyUserData>, Option<AnyUserData>)| {
                fn cv(x: Option<AnyUserData>) -> Result<IntVec> {
                    if let Some(x) = x {
                        Ok(x.borrow::<Vector3int16>()?.0)
                    } else {
                        Ok(IntVec { dim: 3, v: [0; 3] })
                    }
                }
                lua.create_userdata(RegionI {
                    min: cv(min)?,
                    max: cv(max)?,
                })
            },
        )?,
    )?;
    region.set_readonly(true);
    globals.set("Region3int16", region)?;
    install_vector3(lua)?;
    register_numeric_codecs(lua)?;
    Ok(())
}
fn install_int_ctor(lua: &Lua, g: &mlua::Table, name: &str, dim: u8) -> Result<()> {
    let t = lua.create_table()?;
    if dim == 2 {
        t.set(
            "new",
            lua.create_function(|lua, (a, b): (Option<Value>, Option<Value>)| {
                let v = [
                    narrow(lua_number(a.as_ref())),
                    narrow(lua_number(b.as_ref())),
                    0,
                ];
                lua.create_userdata(Vector2int16(IntVec { dim: 2, v }))
            })?,
        )?;
    } else {
        t.set(
            "new",
            lua.create_function(
                |lua, (a, b, c): (Option<Value>, Option<Value>, Option<Value>)| {
                    let v = [
                        narrow(lua_number(a.as_ref())),
                        narrow(lua_number(b.as_ref())),
                        narrow(lua_number(c.as_ref())),
                    ];
                    lua.create_userdata(Vector3int16(IntVec { dim: 3, v }))
                },
            )?,
        )?;
    }
    t.set_readonly(true);
    g.set(name, t)
}

fn install_vector3(lua: &Lua) -> Result<()> {
    let vector = lua.globals().get::<mlua::Table>("vector")?;
    let fn_dot: mlua::Function = vector.get("dot")?;
    let fn_cross: mlua::Function = vector.get("cross")?;
    let fn_lerp: mlua::Function = vector.get("lerp")?;
    let fn_angle: mlua::Function = vector.get("angle")?;
    let fn_abs: mlua::Function = vector.get("abs")?;
    let fn_floor: mlua::Function = vector.get("floor")?;
    let fn_ceil: mlua::Function = vector.get("ceil")?;
    let fn_sign: mlua::Function = vector.get("sign")?;
    let fn_min: mlua::Function = vector.get("min")?;
    let fn_max: mlua::Function = vector.get("max")?;
    let fn_fuzzy_eq = lua.create_function(|_, (a, b, epsilon): (Vector, Vector, Option<f64>)| {
        let e = epsilon.unwrap_or(1e-5);
        if !e.is_finite() || e.abs() > 0.1 {
            return Err(mlua::Error::RuntimeError(
                "The eps value provided to FuzzyEq should be a small positive value <= 0.1"
                    .into(),
            ));
        }
        let eps_f32 = e.abs() as f32;
        let component = |x: f32, y: f32| x == y || (x - y).abs() <= eps_f32 * (1.0 + x.abs());
        Ok(component(a.x(), b.x()) && component(a.y(), b.y()) && component(a.z(), b.z()))
    })?;

    let mt = lua.create_table()?;
    mt.set("__type", "Vector3")?;
    mt.set("__metatable", "immutable Vector3")?;
    mt.set(
        "__index",
        lua.create_function(move |_, (v, key): (Vector, Value)| {
            let Value::String(s) = key else {
                return Err(mlua::Error::RuntimeError(format!(
                    "attempt to index Vector3 with '{}'",
                    key.type_name()
                )));
            };
            let bytes = s.as_bytes();
            match &*bytes {
                b"X" | b"x" => Ok(Value::Number(v.x() as f64)),
                b"Y" | b"y" => Ok(Value::Number(v.y() as f64)),
                b"Z" | b"z" => Ok(Value::Number(v.z() as f64)),
                b"Magnitude" | b"magnitude" => {
                    let m = (v.x() * v.x() + v.y() * v.y() + v.z() * v.z()).sqrt();
                    Ok(Value::Number(m as f64))
                }
                b"Unit" | b"unit" => {
                    let inv = 1.0f32 / (v.x() * v.x() + v.y() * v.y() + v.z() * v.z()).sqrt();
                    Ok(Value::Vector(Vector::new(
                        v.x() * inv,
                        v.y() * inv,
                        v.z() * inv,
                    )))
                }
                b"Dot" | b"dot" => Ok(Value::Function(fn_dot.clone())),
                b"Cross" | b"cross" => Ok(Value::Function(fn_cross.clone())),
                b"Lerp" | b"lerp" => Ok(Value::Function(fn_lerp.clone())),
                b"Angle" => Ok(Value::Function(fn_angle.clone())),
                b"Abs" => Ok(Value::Function(fn_abs.clone())),
                b"Floor" => Ok(Value::Function(fn_floor.clone())),
                b"Ceil" => Ok(Value::Function(fn_ceil.clone())),
                b"Sign" => Ok(Value::Function(fn_sign.clone())),
                b"Min" => Ok(Value::Function(fn_min.clone())),
                b"Max" => Ok(Value::Function(fn_max.clone())),
                b"FuzzyEq" => Ok(Value::Function(fn_fuzzy_eq.clone())),
                _ => Err(mlua::Error::RuntimeError(format!(
                    "attempt to index Vector3 with '{}'",
                    s.to_string_lossy()
                ))),
            }
        })?,
    )?;
    mt.set(
        "__newindex",
        lua.create_function(|_, (_a, _b, _c): (Value, Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(
                "Vector3 values are immutable".into(),
            ))
        })?,
    )?;
    mt.set_readonly(true);
    lua.set_type_metatable::<Vector>(Some(mt));
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(|_, (x, y, z): (Option<f64>, Option<f64>, Option<f64>)| {
            Ok(Vector::new(
                x.unwrap_or(0.) as f32,
                y.unwrap_or(0.) as f32,
                z.unwrap_or(0.) as f32,
            ))
        })?,
    )?;
    let from_normal_id = lua.create_function(|_, item: AnyUserData| {
        if !super::enums::enum_item_matches(&item, "NormalId")? {
            return Err(mlua::Error::RuntimeError(
                "Enum.NormalId item expected".into(),
            ));
        }
        let face = super::enums::enum_item_value(&item)?;
        if !(0..6).contains(&face) {
            return Err(mlua::Error::RuntimeError(
                "Enum.NormalId item expected".into(),
            ));
        }
        let axis = face % 3;
        let sign = if face < 3 { 1.0 } else { -1.0 };
        Ok(Vector::new(
            if axis == 0 { sign } else { 0.0 },
            if axis == 1 { sign } else { 0.0 },
            if axis == 2 { sign } else { 0.0 },
        ))
    })?;
    t.set("FromNormalId", from_normal_id.clone())?;
    t.set("fromNormalId", from_normal_id)?;
    let from_axis = lua.create_function(|_, item: AnyUserData| {
        if !super::enums::enum_item_matches(&item, "Axis")? {
            return Err(mlua::Error::RuntimeError("Enum.Axis item expected".into()));
        }
        match super::enums::enum_item_value(&item)? {
            0 => Ok(Vector::new(1.0, 0.0, 0.0)),
            1 => Ok(Vector::new(0.0, 1.0, 0.0)),
            2 => Ok(Vector::new(0.0, 0.0, 1.0)),
            _ => Err(mlua::Error::RuntimeError("Enum.Axis item expected".into())),
        }
    })?;
    t.set("FromAxis", from_axis.clone())?;
    t.set("fromAxis", from_axis)?;
    for (name, x, y, z) in [
        ("zero", 0., 0., 0.),
        ("one", 1., 1., 1.),
        ("xAxis", 1., 0., 0.),
        ("yAxis", 0., 1., 0.),
        ("zAxis", 0., 0., 1.),
    ] {
        t.set(name, Vector::new(x, y, z))?;
    }
    t.set_readonly(true);
    lua.globals().set("Vector3", t)?;
    Ok(())
}

#[inline]
fn finite_json(n: f64) -> Json {
    if n.is_finite() {
        serde_json::Number::from_f64(n)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    } else {
        let s = if n.is_nan() {
            "nan"
        } else if n.is_sign_positive() {
            "inf"
        } else {
            "-inf"
        };
        let mut m = serde_json::Map::new();
        m.insert("$number".to_owned(), Json::String(s.to_owned()));
        Json::Object(m)
    }
}
#[inline]
fn tagged_field<'a>(v: &'a Json, key: &str) -> Option<&'a Json> {
    let obj = v.as_object()?;
    if obj.len() == 1 {
        obj.iter()
            .next()
            .and_then(|(k, val)| (k == key).then_some(val))
    } else {
        obj.get(key)
    }
}
#[inline]
fn json_num(v: &Json) -> Result<f64> {
    if let Some(n) = v.as_f64() {
        return Ok(n);
    }
    match tagged_field(v, "$number").and_then(Json::as_str) {
        Some("nan") => Ok(f64::NAN),
        Some("inf") => Ok(f64::INFINITY),
        Some("-inf") => Ok(f64::NEG_INFINITY),
        _ => Err(mlua::Error::RuntimeError("numeric value expected".into())),
    }
}
#[inline]
fn array<const N: usize>(v: &Json, key: &str) -> Result<[f64; N]> {
    let a = tagged_field(v, key)
        .and_then(Json::as_array)
        .filter(|a| a.len() == N)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{key} requires {N} components")))?;
    let mut out = [0.0; N];
    for (slot, x) in out.iter_mut().zip(a) {
        *slot = json_num(x)?;
    }
    Ok(out)
}
fn decode_v2(lua: &Lua, v: &Json) -> Result<Value> {
    let [x, y] = array::<2>(v, "$vector2")?;
    Ok(Value::UserData(lua.create_userdata(Vector2::new(x, y))?))
}
fn encode_v2(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Vector2>() else {
        return Ok(None);
    };
    let mut m = serde_json::Map::new();
    m.insert(
        "$vector2".to_owned(),
        Json::Array(vec![finite_json(v.x), finite_json(v.y)]),
    );
    Ok(Some(Json::Object(m)))
}
fn decode_color(lua: &Lua, v: &Json) -> Result<Value> {
    let [r, g, b] = array::<3>(v, "$color3")?;
    let color = Color3 { r, g, b };
    if !color.valid() {
        return Err(mlua::Error::RuntimeError(
            "Color3 components must be finite".into(),
        ));
    }
    Ok(Value::UserData(lua.create_userdata(color)?))
}
fn encode_color(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Color3>() else {
        return Ok(None);
    };
    let mut m = serde_json::Map::new();
    m.insert(
        "$color3".to_owned(),
        Json::Array(vec![finite_json(v.r), finite_json(v.g), finite_json(v.b)]),
    );
    Ok(Some(Json::Object(m)))
}
#[inline]
fn parse_i16_component(item: &Json, what: &str) -> Result<i32> {
    if let Some(i) = item.as_i64() {
        if i < i64::from(i16::MIN) || i > i64::from(i16::MAX) {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(i as i32);
    }
    if let Some(u) = item.as_u64() {
        if u > i16::MAX as u64 {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(u as i32);
    }
    if let Some(f) = item
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        if f < f64::from(i16::MIN) || f > f64::from(i16::MAX) {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(f as i32);
    }
    Err(mlua::Error::RuntimeError(format!(
        "{what} component must be an integer"
    )))
}
fn decode_int_dim(lua: &Lua, v: &Json, key: &str, dim: u8) -> Result<Value> {
    let raw = tagged_field(v, key)
        .and_then(Json::as_array)
        .filter(|a| a.len() == dim as usize)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{key} requires {dim} components")))?;
    let mut vals = [0; 3];
    for (slot, n) in vals.iter_mut().zip(raw) {
        *slot = parse_i16_component(n, key)?;
    }
    let v = IntVec { dim, v: vals };
    if dim == 2 {
        Ok(Value::UserData(lua.create_userdata(Vector2int16(v))?))
    } else {
        Ok(Value::UserData(lua.create_userdata(Vector3int16(v))?))
    }
}
fn decode_i2(lua: &Lua, v: &Json) -> Result<Value> {
    decode_int_dim(lua, v, "$vector2int16", 2)
}
fn decode_i3(lua: &Lua, v: &Json) -> Result<Value> {
    decode_int_dim(lua, v, "$vector3int16", 3)
}
fn encode_i2(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<Vector2int16>() {
        return Ok(Some(json!({"$vector2int16":[v.0.v[0],v.0.v[1]]})));
    }
    Ok(None)
}
fn encode_i3(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<Vector3int16>() {
        return Ok(Some(json!({"$vector3int16":[v.0.v[0],v.0.v[1],v.0.v[2]]})));
    }
    Ok(None)
}
fn decode_region(lua: &Lua, v: &Json) -> Result<Value> {
    let Some([min_json, max_json]) = tagged_field(v, "$region3int16")
        .and_then(Json::as_array)
        .map(Vec::as_slice)
    else {
        return Err(mlua::Error::RuntimeError(
            "$region3int16 requires Min and Max".into(),
        ));
    };
    let read = |a: &Json| -> Result<IntVec> {
        let inner = tagged_field(a, "$vector3int16").unwrap_or(a);
        let Some([x, y, z]) = inner.as_array().map(Vec::as_slice) else {
            return Err(mlua::Error::RuntimeError(
                "region point must have three components".into(),
            ));
        };
        Ok(IntVec {
            dim: 3,
            v: [
                parse_i16_component(x, "$region3int16")?,
                parse_i16_component(y, "$region3int16")?,
                parse_i16_component(z, "$region3int16")?,
            ],
        })
    };
    Ok(Value::UserData(lua.create_userdata(RegionI {
        min: read(min_json)?,
        max: read(max_json)?,
    })?))
}
fn encode_region(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<RegionI>() {
        Ok(Some(json!({"$region3int16":[v.min.v,v.max.v]})))
    } else {
        Ok(None)
    }
}
fn register_numeric_codecs(lua: &Lua) -> Result<()> {
    use super::values::{register_codec, Codec};
    for codec in [
        Codec {
            key: "$vector2",
            type_name: "Vector2",
            decode: decode_v2,
            encode: encode_v2,
        },
        Codec {
            key: "$color3",
            type_name: "Color3",
            decode: decode_color,
            encode: encode_color,
        },
        Codec {
            key: "$vector2int16",
            type_name: "Vector2int16",
            decode: decode_i2,
            encode: encode_i2,
        },
        Codec {
            key: "$vector3int16",
            type_name: "Vector3int16",
            decode: decode_i3,
            encode: encode_i3,
        },
        Codec {
            key: "$region3int16",
            type_name: "Region3int16",
            decode: decode_region,
            encode: encode_region,
        },
    ] {
        register_codec(lua, codec)?;
    }
    Ok(())
}

// Intentionally useful local parity checks; host integration owns the shared
// Luau fixture runner and codec tests.
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn int16_wraps_and_truncates() {
        assert_eq!(narrow(-1.9), -1);
        assert_eq!(narrow(32768.), -32768);
        assert_eq!(narrow(65537.), 1);
        assert_eq!(narrow(f64::NAN), 0);
    }
    #[test]
    fn color_hsv_red_uses_one() {
        assert_eq!(
            Color3 {
                r: 1.,
                g: 0.,
                b: 0.
            }
            .hsv(),
            (1., 1., 1.)
        );
    }
    #[test]
    fn fuzzy_has_relative_f32_tolerance() {
        assert!(fuzzy(10000.0, 10000.5, 0.0001));
    }
    #[test]
    fn vector3_index_and_dual_int16_codecs_avoid_intermediate_wrappers() {
        let lua = Lua::new();
        super::super::enums::install(&lua).unwrap();
        install(&lua).unwrap();
        lua.load(
            r#"
            local z = Vector3.zero.Unit
            assert(z.X ~= z.X and z.Y ~= z.Y and z.Z ~= z.Z)
            local v = Vector3.new(3, 4, 12)
            assert(v.Magnitude == 13 and v.magnitude == 13)
            assert(v.Unit:FuzzyEq(Vector3.new(3/13, 4/13, 12/13)))
            assert(not pcall(function() return v.UnknownField end))
            assert(not pcall(function() return v[1] end))
            assert(tostring(Color3.new(0.25, 0.5, 1)) == "0.25, 0.5, 1")
            "#,
        )
        .exec()
        .unwrap();

        let wrapped_reg = json!({
            "$region3int16": [
                {"$vector3int16": [-10.0, 0, 25]},
                [10, 20.0, 30]
            ]
        });
        let decoded = super::super::values::from_json(&lua, &wrapped_reg).unwrap();
        assert_eq!(
            super::super::values::to_json(&lua, &decoded).unwrap(),
            json!({"$region3int16": [[-10, 0, 25], [10, 20, 30]]})
        );
    }
}
