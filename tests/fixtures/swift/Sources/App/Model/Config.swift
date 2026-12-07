struct Config: Codable {
    let name: String
    var count = 0
    var values: [Int] = []
    private var hidden = 0

    mutating func fill(from other: Config) {
        count = other.count
        hidden = other.hidden
    }

    func doubled() -> Int { count * 2 + hidden }
}

protocol Labeled {
    var label: String { get }
}

final class Tagged: Labeled {
    let label: String

    init(label: String) {
        self.label = label
    }
}

final class Failure {
    var message: String? { nil }
}
