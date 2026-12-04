struct Widget;

trait Render {
    fn render(&self);
}

trait Paint {
    fn render(&self);
}

impl Widget {
    fn render(&self) {
        let inherent = 1;
    }
}

impl Render for Widget {
    fn render(&self) {
        let via_render = 2;
    }
}

impl Paint for Widget {
    fn render(&self) {
        let via_paint = 3;
    }
}
