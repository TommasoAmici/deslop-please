func admit(_ queue: Queue) {
    queue.items.append(1)
}

func reset(_ queue: Queue) {
    queue.items = []
}
