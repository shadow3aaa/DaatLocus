struct Varyings {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) drift: vec2f,
    @location(2) shape: vec2f, // aspect ratio and layer opacity
}

struct Params {
    rect: vec4f,
    view: vec4f,
    treatment: vec4f,
    primary_container: vec4f,
    secondary_container: vec4f,
    primary: vec4f,
}
@group(0) @binding(0) var<uniform> params: Params;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Varyings {
    let rect = params.rect;
    let view = params.view;
    let uv = vec2f(f32(i & 1u), f32(i >> 1u));
    let screen = (rect.xy + uv * rect.zw) / view.xy;
    var out: Varyings;
    out.position = vec4f(screen * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.);
    out.uv = uv;
    out.drift = vec2f(sin(view.z), cos(view.z));
    out.shape = vec2f(rect.z / max(rect.w, 1.), view.w);
    return out;
}

// Soft pools of refracted light. Shear each ellipse along a different axis
// so the colours meet in folds instead of forming concentric rings.
fn pool(p: vec2f, center: vec2f, radius: vec2f, shear: f32) -> f32 {
    let d = (p - center) / radius;
    let q = vec2f(d.x + shear * d.y, d.y);
    return exp2(-2.8 * dot(q, q));
}

@fragment
fn fs(v: Varyings) -> @location(0) vec4f {
    if params.treatment.x > 0.5 {
        return avatar(v);
    }
    let aspect = clamp(v.shape.x, 0.65, 2.2);
    let p = vec2f(v.uv.x * aspect, v.uv.y);
    let drift = v.drift * vec2f(0.10, 0.08);
    let mint = pool(p, vec2f(0.15 * aspect, 0.08) + drift, vec2f(0.57, 0.42), -0.65);
    let lilac = pool(p, vec2f(0.85 * aspect, 0.20) - drift.yx, vec2f(0.66, 0.54), 0.82);
    let peach = pool(p, vec2f(0.74 * aspect, 1.01) + drift.yx, vec2f(0.72, 0.39), -0.65);
    let sum = mint + lilac + peach;
    let color = (mint * vec3f(0.22, 0.79, 0.70) + lilac * vec3f(0.55, 0.40, 0.91)
               + peach * vec3f(1.0, 0.58, 0.44)) / max(sum, 0.0001);
    return vec4f(color, v.shape.y * min(sum, 1.));
}

fn avatar(v: Varyings) -> vec4f {
    let p = v.uv * 2.0 - 1.0;
    let d = length(p);
    let aa = max(0.5 * fwidth(d), 0.001);
    let alpha = 1.0 - smoothstep(0.95 - aa, 0.95 + aa, d);

    // Drift the tonal gradient without introducing hues outside the theme.
    let q = p + 0.14 * sin(vec2f(p.y, p.x) * 2.8 + v.drift);
    let soft = pool(q, vec2f(-0.38, -0.40) + 0.24 * v.drift, vec2f(1.22, 0.83), -0.38);
    let shade = pool(q, vec2f(0.46, 0.48) - 0.21 * v.drift.yx, vec2f(1.13, 0.90), 0.44);
    let base = mix(params.primary_container.rgb, params.secondary_container.rgb, 0.65 * soft);
    let color = mix(base, params.primary.rgb, 0.06 + 0.24 * shade);
    return vec4f(color, alpha * v.shape.y);
}
