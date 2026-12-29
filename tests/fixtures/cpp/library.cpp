// Calls into the standard library, which calls back at each `INTO` line.
#include <algorithm>
#include <functional>
#include <map>
#include <memory>
#include <numeric>
#include <sstream>
#include <string>
#include <vector>

namespace {

struct Point {
  int x;

  bool operator<(const Point &other) const {
    return x < other.x; // INTO: operator
  }
};

struct Closes {
  int *closed;

  ~Closes() {
    ++*closed; // INTO: destructor
  }
};

std::ostream &operator<<(std::ostream &out, const Point &point) {
  return out << point.x; // INTO: stream
}

bool descending(int a, int b) {
  return a > b; // INTO: function pointer
}

} // namespace

int main() {
  std::vector<int> numbers{3, 1, 2, 4}; // STEP: begin
  std::sort(numbers.begin(), numbers.end(), descending);
  std::sort(numbers.begin(), numbers.end(), [](int a, int b) {
    return a < b; // INTO: lambda
  });

  std::map<Point, std::string> names;
  names[Point{1}] = "one";
  names[Point{2}] = std::string(40, 'x');

  int closed = 0;
  {
    auto closes = std::make_unique<Closes>(Closes{&closed});
    auto shared = std::make_shared<Closes>(Closes{&closed});
  }

  std::function<int(int)> twice = [](int x) {
    return x * 2; // INTO: std::function
  };
  std::ostringstream text;
  text << Point{twice(closed)};

  // Optimized code has this loop in `main`, too long to step through.
  std::vector<long> many(5'000'000, 1);
  long sum = std::accumulate(many.begin(), many.end(), 0L);
  return sum == 5'000'000 ? 0 : 1; // INTO: last
}
