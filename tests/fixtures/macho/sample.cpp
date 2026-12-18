#include <cstdint>
#include <cstdio>

namespace demo {

template <typename T>
struct Pair {
    T first;
    T second;
};

__attribute__((noinline))
int64_t combine(const Pair<int32_t> &pair, int64_t factor) {
    int64_t sum = static_cast<int64_t>(pair.first) + static_cast<int64_t>(pair.second);
    return sum * factor;
}

} // namespace demo

int main(int argc, char **argv) {
    (void)argv;
    demo::Pair<int32_t> p{argc + 1, argc + 2};
    std::printf("%lld\n", static_cast<long long>(demo::combine(p, 9)));
    return 0;
}
