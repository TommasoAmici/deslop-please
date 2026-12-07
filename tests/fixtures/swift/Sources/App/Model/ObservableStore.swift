import Observation

@Observable
final class Store {
    var value = 0
    private var hidden = 0

    func peek() -> Int { hidden }
}

@Observable
final class ObservableBag {
    var items: [Int] = []
}
