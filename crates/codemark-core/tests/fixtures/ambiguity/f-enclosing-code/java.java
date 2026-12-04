class Store {
    void put(int value) {
        flush();
    }

    void put(String value) {
        flush();
    }
}
