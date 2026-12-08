#include <algorithm>
#include <cstdio>
#include <vector>

int main() {
    std::vector<int> values{3, 1, 2};
    std::for_each(values.begin(), values.end(), [](int &value) { // stepping: for_each
        value *= 2; // stepping: lambda
    });
    std::printf("%d\n", values[0]);
    return 0;
}
