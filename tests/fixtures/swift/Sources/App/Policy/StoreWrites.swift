func write(_ store: Store, _ bag: ObservableBag) {
    store.value = 1
    bag.items = []
}
