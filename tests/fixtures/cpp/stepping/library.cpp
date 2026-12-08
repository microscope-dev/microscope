#include <stdexcept>

#include "stepping.h"

namespace stepping {

int Gauge::label() const {
    return reading + 1;
}

int Gauge::size() const {
    int doubled = reading * 2; // stepping: size
    return doubled;
}

int scaled(int value) {
    int product = value * 3; // stepping: scaled
    return product;
}

int checked(int value) {
    if (value > 2) {
        throw std::out_of_range("too big"); // stepping: library throw
    }
    return value;
}

}
