final class Guarded {
    var value = 0
    var other = 0
}

final class Box {
    private var secret = 0
    public private(set) var items: [Int] = []
    public private(set) var maybe: [Int]?

    func peek() -> Int { secret }
}
