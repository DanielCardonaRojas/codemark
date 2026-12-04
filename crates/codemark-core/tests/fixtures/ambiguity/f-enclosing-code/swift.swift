protocol Drawable {}

struct Foo {}

extension Foo {
    func draw() {
        render()
    }
}

extension Foo: Drawable {
    func draw() {
        render()
    }
}
