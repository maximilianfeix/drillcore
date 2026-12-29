# A large image: eight layers with 50,000 small files and 500 MB of large files each, then a
# layer that deletes one of them. The contents are random, so they do not compress.
FROM python:3.13-slim
COPY fill.py /fill.py
RUN python /fill.py /opt/l1 50000 500 1
RUN python /fill.py /opt/l2 50000 500 2
RUN python /fill.py /opt/l3 50000 500 3
RUN python /fill.py /opt/l4 50000 500 4
RUN python /fill.py /opt/l5 50000 500 5
RUN python /fill.py /opt/l6 50000 500 6
RUN python /fill.py /opt/l7 50000 500 7
RUN python /fill.py /opt/l8 50000 500 8
RUN rm -r /opt/l3 && chmod -R 700 /opt/l5/pkg0001
