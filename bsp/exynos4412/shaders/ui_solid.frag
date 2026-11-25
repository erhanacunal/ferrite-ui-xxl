// The colour alone: one instruction a pixel where ui_flat's texel makes two.
precision mediump float;
varying vec4 v_color;

void main() {
    gl_FragColor = v_color;
}
