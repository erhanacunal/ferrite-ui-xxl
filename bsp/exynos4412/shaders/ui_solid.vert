// A corner of a shape of plain colour: its position in pixels from the frame's top left and
// a premultiplied colour (the coverage in it), as ui_flat's without the texel.
uniform vec2 scale;
attribute vec2 pos;
attribute vec4 color;
varying vec4 v_color;

void main() {
    v_color = color;
    // scale = 2 / the frame's size: pixels to clip space, +y up (the frame's first line).
    gl_Position = vec4(pos.x * scale.x - 1.0, 1.0 - pos.y * scale.y, 0.0, 1.0);
}
