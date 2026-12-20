struct Params {
    rect: vec4<f32>,
    screen_radius_opacity: vec4<f32>,
    flags: vec4<f32>,
}
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var rgba_or_y: texture_2d<f32>;
@group(0) @binding(3) var chroma: texture_2d<f32>;

@vertex fn vs(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    let u = array<f32,6>(0.,1.,0.,1.,1.,0.);
    let v = array<f32,6>(0.,0.,1.,0.,1.,1.);
    let pos = p.rect.xy + vec2<f32>(u[idx],v[idx]) * p.rect.zw;
    let ndc = pos / p.screen_radius_opacity.xy * 2. - 1.;
    return vec4<f32>(ndc.x,-ndc.y,0.,1.);
}

@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let local = pos.xy - p.rect.xy;
    let uv = local / p.rect.zw;
    var color = textureSampleLevel(rgba_or_y,linear_sampler,uv,0.);
    if (p.flags.x > 0.) {
        let y = (color.r * 255. - 16.) / 219.;
        let c = (textureSampleLevel(chroma,linear_sampler,uv,0.).rg * 255. - 128.) / 224.;
        let rgb = vec3<f32>(y + 1.5748*c.y, y - 0.187324*c.x - 0.468124*c.y, y + 1.8556*c.x);
        color = vec4<f32>(clamp(rgb,vec3<f32>(0.),vec3<f32>(1.)),1.);
    }
    let r = p.screen_radius_opacity.z;
    // The fitted image and pip share a centre. Clip only at the pip boundary.
    let q = abs(local - p.rect.zw * 0.5) - p.flags.zw + r;
    let d = length(max(q,vec2<f32>(0.))) + min(max(q.x,q.y),0.) - r;
    let alpha = color.a * p.screen_radius_opacity.w * clamp(0.5 - d,0.,1.);
    // Windows overlay expects premultiplication in encoded sRGB space.
    let overlay = p.flags.y > 0.;
    let s = select(color.rgb,color.rgb * alpha,overlay);
    let linear = select(pow((s+0.055)/1.055,vec3<f32>(2.4)),s/12.92,s<=vec3<f32>(0.04045));
    return vec4<f32>(select(linear*alpha,linear,overlay),alpha);
}
