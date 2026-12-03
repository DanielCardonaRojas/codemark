class Host {
    void wire() {
        register(new Foo() {
            public void run() {
                int foo = 1;
            }
        });
        register(new Bar() {
            public void run() {
                int bar = 2;
            }
        });
    }
}
