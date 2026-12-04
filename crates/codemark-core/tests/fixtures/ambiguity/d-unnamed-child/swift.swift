protocol Drawable {}

struct Foo {}

extension Foo {
    func draw() {
        let plain = 1
    }
}

extension Foo: Drawable {
    func draw() {
        let conforming = 2
    }
}
