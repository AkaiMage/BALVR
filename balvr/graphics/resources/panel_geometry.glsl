 #version 300 es
 precision highp float;
 
 // One panel in the room. +Y of a corner is the panel's up edge. `curve` is the arc from the
 // center to each side edge, in radians: 0 is the flat rectangle, and a positive value keeps the
 // width as the arc length while the edges come toward the viewer (+Z of right × up). The picture
 // follows that arc, not the chord. Columns must match `CURVE_COLUMNS` in the panel pass.
 // `uv_rect` is [u0, v0, u1, v1] from the top left of the stream picture, for the eye being drawn:
 // a 3D panel shows each eye its own view of the picture.
 
 const int CURVE_COLUMNS = 32;
 
 uniform mat4 view_proj;
 uniform vec3 center;
 uniform vec3 right_edge;
 uniform vec3 up_edge;
 uniform vec4 uv_rect;
 uniform float curve;
 
 out highp vec2 uv;
 
 void main() {
     int quad = gl_VertexID / 6;
     int corner = gl_VertexID - quad * 6;
     if (corner == 3) corner = 2;
     else if (corner == 4) corner = 1;
     else if (corner == 5) corner = 3;
     float x0 = float(quad) / float(CURVE_COLUMNS) * 2.0 - 1.0;
     float x1 = float(quad + 1) / float(CURVE_COLUMNS) * 2.0 - 1.0;
     float along = float(corner & 1);
     float up_side = float(corner >> 1);
     vec2 xy = vec2(mix(x0, x1, along), mix(-1.0, 1.0, up_side));
 
     float x = xy.x;
     float z = 0.0;
     if (curve > 0.0001) {
         float angle = xy.x * curve;
         x = sin(angle) / curve;
         z = (1.0 - cos(angle)) / curve;
     }
     vec3 normal = normalize(cross(right_edge, up_edge));
     vec3 pos = center + right_edge * x + up_edge * xy.y + normal * (z * length(right_edge));
     gl_Position = view_proj * vec4(pos, 1.0);
     float u = mix(uv_rect.x, uv_rect.z, xy.x * 0.5 + 0.5);
     // Panel +Y is the top of the picture. The stream texture stores that row at GL v = 1.
     float v = 1.0 - mix(uv_rect.y, uv_rect.w, 0.5 - xy.y * 0.5);
     uv = vec2(u, v);
 }
