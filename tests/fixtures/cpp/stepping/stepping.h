#pragma once

namespace stepping {

struct Named {
    virtual ~Named() = default;
    virtual int label() const = 0;
};

struct Sized {
    virtual ~Sized() = default;
    virtual int size() const = 0;
};

struct Gauge : Named, Sized {
    explicit Gauge(int reading) : reading(reading) {}
    int label() const override;
    int size() const override;
    int reading;
};

int scaled(int value);

int checked(int value);

}
