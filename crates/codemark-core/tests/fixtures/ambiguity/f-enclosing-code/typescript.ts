class Box {
    get value(): number {
        this.touch();
        return 1;
    }

    set value(v: number) {
        this.touch();
        this.stored = v;
    }
}
